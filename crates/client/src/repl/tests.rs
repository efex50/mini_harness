use super::*;

fn sample_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow_once".to_string(),
            name: "Allow once".to_string(),
            kind: "allow_once".to_string(),
        },
        PermissionOption {
            option_id: "allow_always".to_string(),
            name: "Allow always".to_string(),
            kind: "allow_always".to_string(),
        },
        PermissionOption {
            option_id: "reject_once".to_string(),
            name: "Reject".to_string(),
            kind: "reject_once".to_string(),
        },
    ]
}

#[test]
fn parses_permission_choice_numeric_and_shorthands() {
    let opts = sample_options();

    assert!(matches!(
        parse_permission_choice("1", &opts),
        Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
    ));
    assert!(matches!(
        parse_permission_choice(" 2 ", &opts),
        Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
    ));
    assert!(matches!(
        parse_permission_choice("3", &opts),
        Some(PermissionDecision::Reject)
    ));

    assert!(matches!(
        parse_permission_choice("y", &opts),
        Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
    ));
    assert!(matches!(
        parse_permission_choice("YES", &opts),
        Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
    ));
    assert!(matches!(
        parse_permission_choice("a", &opts),
        Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
    ));
    assert!(matches!(
        parse_permission_choice("always", &opts),
        Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
    ));
    assert!(matches!(
        parse_permission_choice("n", &opts),
        Some(PermissionDecision::Reject)
    ));
    assert!(matches!(
        parse_permission_choice("No", &opts),
        Some(PermissionDecision::Reject)
    ));
    assert!(matches!(
        parse_permission_choice("reject", &opts),
        Some(PermissionDecision::Reject)
    ));
}

#[test]
fn parses_permission_choice_invalid_and_empty_options() {
    let opts = sample_options();
    assert!(parse_permission_choice("", &opts).is_none());
    assert!(parse_permission_choice("   ", &opts).is_none());
    assert!(parse_permission_choice("0", &opts).is_none());
    assert!(parse_permission_choice("4", &opts).is_none());
    assert!(parse_permission_choice("maybe", &opts).is_none());

    assert!(matches!(
        parse_permission_choice("y", &[]),
        Some(PermissionDecision::SelectOption(ref id)) if id == "allow_once"
    ));
    assert!(matches!(
        parse_permission_choice("a", &[]),
        Some(PermissionDecision::AllowAlways(ref id)) if id == "allow_always"
    ));
    assert!(matches!(
        parse_permission_choice("n", &[]),
        Some(PermissionDecision::Reject)
    ));
    assert!(parse_permission_choice("1", &[]).is_none());
}

#[test]
fn parses_subagent_args_variants() {
    let basic = parse_subagent_args("claude summarize src/main.rs").unwrap();
    assert_eq!(basic.backend.as_deref(), Some("claude"));
    assert_eq!(basic.model, None);
    assert_eq!(basic.prompt, "summarize src/main.rs");

    let with_space_model = parse_subagent_args("agy --model gemini-2.5-pro inspect tests").unwrap();
    assert_eq!(with_space_model.backend.as_deref(), Some("agy"));
    assert_eq!(with_space_model.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(with_space_model.prompt, "inspect tests");

    let with_eq_model =
        parse_subagent_args("  gemini --model=gemini-2.5-flash   check Cargo.toml  ").unwrap();
    assert_eq!(with_eq_model.backend.as_deref(), Some("gemini"));
    assert_eq!(with_eq_model.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(with_eq_model.prompt, "check Cargo.toml");
}

#[test]
fn rejects_invalid_subagent_args() {
    assert!(parse_subagent_args("").is_err());
    assert!(parse_subagent_args("   ").is_err());
    assert!(parse_subagent_args("claude").is_err());
    assert!(parse_subagent_args("claude --model").is_err());
    assert!(parse_subagent_args("claude --model opus").is_err());
    assert!(parse_subagent_args("claude --model=opus").is_err());
    assert!(parse_subagent_args("claude --model= do something").is_err());
}

#[test]
fn line_editor_utf8_turkish_and_editing_shortcuts() {
    let mut ed = LineEditor::new();
    for c in "merhaba ğüşçıöİ!".chars() {
        ed.insert_char(c);
    }
    assert_eq!(ed.buf, "merhaba ğüşçıöİ!");
    assert_eq!(ed.cursor, ed.buf.len());

    // Backspace at start is a safe no-op.
    ed.move_home();
    assert_eq!(ed.cursor, 0);
    assert!(!ed.backspace());
    assert_eq!(ed.cursor, 0);
    assert_eq!(ed.buf, "merhaba ğüşçıöİ!");

    // Right/Left across multi-byte Turkish chars.
    ed.move_end();
    ed.move_left(); // before '!'
    ed.move_left(); // before 'İ'
    assert_eq!(&ed.buf[ed.cursor..], "İ!");
    assert!(ed.delete_char()); // deletes 'İ'
    assert_eq!(ed.buf, "merhaba ğüşçıö!");

    // Ctrl+W deletes previous word; Ctrl+U deletes to start; Ctrl+K deletes to end.
    ed.move_end();
    assert!(ed.delete_word_backward()); // deletes "ğüşçıö!"
    assert_eq!(ed.buf, "merhaba ");
    ed.move_left(); // before trailing space
    assert!(ed.delete_to_end());
    assert_eq!(ed.buf, "merhaba");
    ed.move_right();
    assert!(ed.delete_to_start());
    assert_eq!(ed.buf, "");
    assert_eq!(ed.cursor, 0);
}

#[test]
fn line_editor_sanitizes_tabs_newlines_and_controls_on_paste() {
    let mut ed = LineEditor::new();
    ed.insert_paste("a\tb\r\nc\nd\re\x07f");
    assert_eq!(ed.buf, "a    b c d ef");
    assert_eq!(ed.cursor, ed.buf.len());
}

#[test]
fn line_editor_history_preserves_draft_and_skips_dups() {
    let mut ed = LineEditor::new();
    ed.push_history("");
    ed.push_history("   ");
    ed.push_history("first");
    ed.push_history("first"); // consecutive duplicate skipped
    ed.push_history("second");
    assert_eq!(ed.history, vec!["first", "second"]);

    for c in "draft text".chars() {
        ed.insert_char(c);
    }
    assert!(ed.history_up());
    assert_eq!(ed.buf, "second");
    assert!(ed.history_up());
    assert_eq!(ed.buf, "first");
    assert!(!ed.history_up()); // already at oldest

    assert!(ed.history_down());
    assert_eq!(ed.buf, "second");
    assert!(ed.history_down()); // past newest restores draft
    assert_eq!(ed.buf, "draft text");
    assert!(!ed.history_down());
}

#[test]
fn compute_repl_suggestions_covers_commands_and_submenus() {
    let models = SessionModels {
        current_model: Some("opus".to_string()),
        available: vec![
            ModelInfo {
                id: "opus".to_string(),
                name: "Opus 5.5".to_string(),
                description: None,
            },
            ModelInfo {
                id: "sonnet".to_string(),
                name: "Sonnet 5.5".to_string(),
                description: None,
            },
        ],
        current_reasoning: Some("high".to_string()),
        available_reasoning: Vec::new(),
        ..Default::default()
    };
    let recent_sessions = vec![
        SessionSummary {
            session_id: "sess-abc123".to_string(),
            backend: "claude".to_string(),
            agent_name: "claude".to_string(),
            cwd: ".".to_string(),
            model: Some("opus".to_string()),
            updated_at_secs: 200,
            turn_count: 4,
            preview: "refactor repl".to_string(),
        },
        SessionSummary {
            session_id: "sess-xyz789".to_string(),
            backend: "agy".to_string(),
            agent_name: "agy".to_string(),
            cwd: ".".to_string(),
            model: None,
            updated_at_secs: 100,
            turn_count: 2,
            preview: "fix tests".to_string(),
        },
    ];
    let default_settings = HarnessSettings::default();
    let sample_skills = vec![
        ("user:guide".to_string(), "User guide".to_string()),
        ("repo:deploy".to_string(), "Deploy checklist".to_string()),
    ];
    let ctx = ReplSuggestionCtx {
        backend_preset: BackendPreset::Claude,
        backend_label: "claude",
        models: &models,
        settings: &default_settings,
        active_session_id: "sess-abc123",
        recent_sessions: &recent_sessions,
        skills: &sample_skills,
    };

    // Top-level /m
    let top_m: Vec<String> = compute_repl_suggestions("/m", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_m, vec!["/model", "/mode"]);

    // Top-level /co -> /compact
    let top_co: Vec<String> = compute_repl_suggestions("/co", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_co, vec!["/compact"]);

    // Top-level /st -> /status, /stats
    let top_st: Vec<String> = compute_repl_suggestions("/st", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_st, vec!["/status", "/stats"]);

    // /backend
    let backends: Vec<String> = compute_repl_suggestions("/backend ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert!(backends.contains(&"/backend agy".to_string()));
    assert!(backends.contains(&"/backend claude".to_string()));
    assert!(backends.contains(&"/backend gemini".to_string()));

    // /model
    let model_sugs = compute_repl_suggestions("/model ", &ctx);
    let opus = model_sugs.iter().find(|s| s.fill == "/model opus").unwrap();
    assert!(opus.desc.contains('*'));
    assert!(
        model_sugs
            .iter()
            .any(|s| s.fill == "/model agy/gemini-4-neon")
    );

    // /model with a second argument: reasoning levels for the current model
    let flash_models = SessionModels {
        current_model: Some("gemini-3.8-flash".to_string()),
        current_reasoning: Some("medium".to_string()),
        ..Default::default()
    };
    let flash_ctx = ReplSuggestionCtx {
        backend_preset: BackendPreset::Agy,
        backend_label: "agy",
        models: &flash_models,
        settings: &default_settings,
        active_session_id: "sess-flash",
        recent_sessions: &[],
        skills: &[],
    };
    let model_reason: Vec<String> =
        compute_repl_suggestions("/model gemini-3.8-flash ", &flash_ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(
        model_reason,
        vec![
            "/model gemini-3.8-flash low",
            "/model gemini-3.8-flash medium",
            "/model gemini-3.8-flash high",
        ]
    );
    let model_reason_q: Vec<String> =
        compute_repl_suggestions("/model gemini-3.8-flash h", &flash_ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(model_reason_q, vec!["/model gemini-3.8-flash high"]);

    // /mode
    let modes: Vec<String> = compute_repl_suggestions("/mode a", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(
        modes,
        vec![
            "/mode auto-read",
            "/mode plan",
            "/mode ask",
            "/mode auto-all"
        ]
    );

    // /net
    let top_n: Vec<String> = compute_repl_suggestions("/n", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_n, vec!["/net"]);
    let nets: Vec<String> = compute_repl_suggestions("/net ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(nets, vec!["/net off", "/net ask", "/net on"]);
    let nets_a: Vec<String> = compute_repl_suggestions("/net a", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(nets_a, vec!["/net ask"]);

    // /session
    let sess_sugs = compute_repl_suggestions("/session ", &ctx);
    assert!(sess_sugs.iter().any(|s| s.fill == "/session new"));
    assert!(sess_sugs.iter().any(|s| s.fill == "/session list"));
    let active_sess = sess_sugs
        .iter()
        .find(|s| s.fill == "/session sess-abc123")
        .unwrap();
    assert!(active_sess.desc.contains('*'));
    assert!(sess_sugs.iter().any(|s| s.fill == "/session sess-xyz789"));

    // /settings + nested submenus
    let settings_sugs = compute_repl_suggestions("/settings ", &ctx);
    assert_eq!(
        settings_sugs
            .iter()
            .map(|s| s.fill.as_str())
            .collect::<Vec<_>>(),
        vec![
            "/settings show",
            "/settings account-strategy",
            "/settings compact-model",
            "/settings compact-reasoning",
            "/settings advisor-model",
            "/settings replay",
            "/settings reset",
        ]
    );
    let strategy_sugs: Vec<String> = compute_repl_suggestions("/settings account-strategy ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(
        strategy_sugs,
        vec![
            "/settings account-strategy failover",
            "/settings account-strategy least_loaded",
            "/settings account-strategy round_robin",
            "/settings account-strategy highest_quota",
            "/settings account-strategy cache_robin",
        ]
    );
    let sticky_sugs: Vec<String> =
        compute_repl_suggestions("/settings account-strategy sticky", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(sticky_sugs, vec!["/settings account-strategy cache_robin"]);
    let default_sugs: Vec<String> =
        compute_repl_suggestions("/settings account-strategy def", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(default_sugs, vec!["/settings account-strategy default"]);
    let replay_keys: Vec<String> = compute_repl_suggestions("/settings replay ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(
        replay_keys,
        vec![
            "/settings replay backend-switch-replay",
            "/settings replay resume-chars",
            "/settings replay subagent-chars",
            "/settings replay budget-tokens",
        ]
    );
    let replay_default: Vec<String> =
        compute_repl_suggestions("/settings replay resume-chars def", &ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(
        replay_default,
        vec!["/settings replay resume-chars default"]
    );
    let cm_sugs = compute_repl_suggestions("/settings compact-model ", &ctx);
    assert!(
        cm_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-model default")
    );
    assert!(
        cm_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-model opus")
    );
    assert!(
        cm_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-model agy/gemini-4-neon")
    );
    let am_sugs = compute_repl_suggestions("/settings advisor-model ", &ctx);
    assert!(
        am_sugs
            .iter()
            .any(|s| s.fill == "/settings advisor-model default")
    );
    assert!(
        am_sugs
            .iter()
            .any(|s| s.fill == "/settings advisor-model opus")
    );
    assert!(
        am_sugs
            .iter()
            .any(|s| s.fill == "/settings advisor-model agy/gemini-4-neon")
    );
    let cr_sugs = compute_repl_suggestions("/settings compact-reasoning ", &ctx);
    assert!(
        cr_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-reasoning default")
    );
    assert!(
        cr_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-reasoning high")
    );
    assert!(
        cr_sugs
            .iter()
            .any(|s| s.fill == "/settings compact-reasoning max")
    );

    // Backend/model-specific reasoning suggestions: agy gemini-3.8-flash omits xhigh/max,
    // while compact-reasoning follows compact_backend/compact_model override when configured.
    let flash_cr: Vec<String> =
        compute_repl_suggestions("/settings compact-reasoning ", &flash_ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert_eq!(
        flash_cr,
        vec![
            "/settings compact-reasoning default",
            "/settings compact-reasoning low",
            "/settings compact-reasoning medium",
            "/settings compact-reasoning high",
        ]
    );
    let compact_claude_settings = HarnessSettings {
        compact_backend: Some("claude".to_string()),
        compact_model: Some("opus".to_string()),
        ..Default::default()
    };
    let compact_override_ctx = ReplSuggestionCtx {
        settings: &compact_claude_settings,
        ..flash_ctx
    };
    let override_cr: Vec<String> =
        compute_repl_suggestions("/settings compact-reasoning ", &compact_override_ctx)
            .into_iter()
            .map(|s| s.fill)
            .collect();
    assert!(override_cr.contains(&"/settings compact-reasoning max".to_string()));

    // /subagent
    let subs: Vec<String> = compute_repl_suggestions("/subagent c", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert!(subs.contains(&"/subagent claude".to_string()));
    assert!(compute_repl_suggestions("/subagent claude ", &ctx).is_empty());

    // /workers and /fleet
    let top_w: Vec<String> = compute_repl_suggestions("/w", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_w, vec!["/workers"]);
    let worker_sugs: Vec<String> = compute_repl_suggestions("/workers ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert!(worker_sugs.contains(&"/workers all".to_string()));
    assert!(worker_sugs.contains(&"/workers tag:".to_string()));
    let fleet_sugs: Vec<String> = compute_repl_suggestions("/fleet ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert!(fleet_sugs.contains(&"/fleet all".to_string()));

    // /skills
    let top_sk: Vec<String> = compute_repl_suggestions("/sk", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(top_sk, vec!["/skills"]);
    let skills_sub: Vec<String> = compute_repl_suggestions("/skills ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(skills_sub, vec!["/skills read"]);
    let skills_read: Vec<String> = compute_repl_suggestions("/skills read ", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(
        skills_read,
        vec!["/skills read user:guide", "/skills read repo:deploy"]
    );
    let skills_read_filter: Vec<String> = compute_repl_suggestions("/skills read dep", &ctx)
        .into_iter()
        .map(|s| s.fill)
        .collect();
    assert_eq!(skills_read_filter, vec!["/skills read repo:deploy"]);
}

#[test]
fn display_width_and_wrapped_cursor_pos_with_turkish_chars() {
    assert_eq!(char_display_width('ğ'), 1);
    assert_eq!(char_display_width('İ'), 1);
    assert_eq!(char_display_width('\u{0307}'), 0);
    assert_eq!(str_display_width("ğüşçıöİ"), 7);
    assert_eq!(str_display_width("claude[opus] ❯ "), 15);

    // Prompt width 15 + 10 Turkish/ASCII chars = 25 total on a 20-col terminal:
    // row 1, col 5.
    let (plain, _) = format_prompt_parts("claude", "opus", Palette { enabled: false });
    let buf = "ğüşçıöİabc";
    let (total_rows, cursor_row, cursor_col) = compute_cursor_pos(&plain, buf, buf.len(), 20);
    assert_eq!(total_rows, 1);
    assert_eq!(cursor_row, 1);
    assert_eq!(cursor_col, 5);

    // Exact boundary wrap: 15 + 5 = 20 cols -> row 1, col 0.
    let exact = "ğüşçı";
    let (t2, r2, c2) = compute_cursor_pos(&plain, exact, exact.len(), 20);
    assert_eq!((t2, r2, c2), (1, 1, 0));

    // Cursor in middle of wrapped line (after "ğüş"): 15 + 3 = 18 -> row 0, col 18.
    let mid = "ğüş".len();
    let (t3, r3, c3) = compute_cursor_pos(&plain, buf, mid, 20);
    assert_eq!((t3, r3, c3), (1, 0, 18));
}

#[test]
fn line_editor_grapheme_cluster_width_movement_and_deletion() {
    // Compound ZWJ emoji, combining accent, and regional indicator flag.
    assert_eq!(str_display_width("a👩‍💻b"), 4);
    assert_eq!(str_display_width("e\u{0301}"), 1);
    assert_eq!(str_display_width("🇹🇷"), 2);

    let mut ed = LineEditor::new();
    ed.insert_paste("a👩‍💻b");
    assert_eq!(ed.buf, "a👩‍💻b");
    assert_eq!(ed.cursor, ed.buf.len());

    // Stepping left moves across 'b', then the entire "👩‍💻" grapheme, then 'a'.
    ed.move_left();
    assert_eq!(&ed.buf[ed.cursor..], "b");
    ed.move_left();
    assert_eq!(&ed.buf[ed.cursor..], "👩‍💻b");
    ed.move_left();
    assert_eq!(ed.cursor, 0);

    // Stepping right past 'a' and deleting deletes the entire "👩‍💻" cluster at once.
    ed.move_right();
    assert_eq!(&ed.buf[ed.cursor..], "👩‍💻b");
    assert!(ed.delete_char());
    assert_eq!(ed.buf, "ab");
    assert_eq!(ed.cursor, 1);

    // Combining mark grapheme cluster ("e\u{0301}") moves and backspaces as one unit.
    ed.clear_line();
    ed.insert_paste("xe\u{0301}y");
    ed.move_left(); // before 'y'
    assert_eq!(&ed.buf[ed.cursor..], "y");
    assert!(ed.backspace()); // removes "e\u{0301}" in a single backspace
    assert_eq!(ed.buf, "xy");
    assert_eq!(ed.cursor, 1);

    // Flag grapheme cluster ("🇹🇷") deletes as a single unit.
    ed.clear_line();
    ed.insert_paste("🇹🇷!");
    ed.move_left(); // before '!'
    assert!(ed.backspace());
    assert_eq!(ed.buf, "!");
    assert_eq!(ed.cursor, 0);
}

#[test]
fn parse_subagent_args_accepts_role_spec_in_backend_slot() {
    let args = parse_subagent_args("coder/claude fix the bug").unwrap();
    assert_eq!(args.backend.as_deref(), Some("coder/claude"));
    let sel = crate::tools::roles::resolve_role_with_loaded(
        args.role.as_deref(),
        args.backend.as_deref(),
        None,
        None,
        false,
        &HarnessSettings::default(),
        &crate::settings::LoadedRoleCandidates::default(),
        |_| crate::tools::roles::BackendHealth::Ready,
    )
    .unwrap();
    assert_eq!(
        (sel.role.as_str(), sel.model.as_deref()),
        ("coder", Some("sonnet"))
    );
}

#[test]
fn slash_net_command_updates_local_guard_and_refuses_remote() {
    use harness_core::net_policy::NetPolicy;

    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let pal = Palette::for_stdout();

    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);
    handle_net_command(&guard, None, "", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);

    handle_net_command(&guard, None, "ask", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::Ask);

    handle_net_command(&guard, None, "on", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::On);

    handle_net_command(&guard, None, "off", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);

    handle_net_command(&guard, None, "bogus", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);

    // Remote sessions must refuse local mutation.
    handle_net_command(&guard, Some("127.0.0.1:7878"), "on", pal, pal);
    assert_eq!(guard.scope().net_policy(), NetPolicy::Off);
}

#[test]
fn slash_settings_account_strategy_handles_empty_arg_aliases_and_preserves_keys() {
    use harness_agent::accounts::AccountStrategy;

    let dir = tempfile::tempdir().unwrap();
    let settings_path = dir.path().join("settings.json");
    let pal = Palette { enabled: false };

    // Empty arg prints usage and does not create settings.json.
    handle_settings_command_at(&settings_path, "account-strategy", pal, pal);
    handle_settings_command_at(&settings_path, "account_strategy   ", pal, pal);
    assert!(!settings_path.exists());

    std::fs::write(
        &settings_path,
        r#"{"compact_model":"haiku","show_thoughts":true,"design":{"panels":{}}}"#,
    )
    .unwrap();

    // Alias `sticky_robin` persists as canonical `cache_robin` while preserving other keys.
    handle_settings_command_at(&settings_path, "account-strategy sticky_robin", pal, pal);
    let loaded = crate::settings::load_settings_from(&settings_path);
    assert_eq!(loaded.account_strategy, AccountStrategy::CacheRobin);
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(raw["account_strategy"], "cache_robin");
    assert_eq!(raw["compact_model"], "haiku");
    assert_eq!(raw["show_thoughts"], true);
    assert_eq!(raw["design"], serde_json::json!({"panels": {}}));

    // Invalid strategy does not overwrite settings.json.
    let before = std::fs::read(&settings_path).unwrap();
    handle_settings_command_at(&settings_path, "account-strategy invalid_mode", pal, pal);
    assert_eq!(std::fs::read(&settings_path).unwrap(), before);

    // `default` resets to the default strategy (cache_robin).
    handle_settings_command_at(&settings_path, "account_strategy default", pal, pal);
    assert_eq!(
        crate::settings::load_settings_from(&settings_path).account_strategy,
        AccountStrategy::CacheRobin
    );
}

#[test]
fn repl_skills_command_lists_reads_and_enforces_repo_trust_and_sanitization() {
    use harness_agent::settings::RepoSkillsMode;
    use harness_agent::skills::{REPO_SKILLS_REL, repo_skills, trust_key};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let settings_path = dir.path().join("settings.json");

    let user_dir = dir.path().join("skills/rust-errors");
    std::fs::create_dir_all(&user_dir).unwrap();
    let secret = format!("mht_{}", "cd".repeat(24));
    std::fs::write(
        user_dir.join("SKILL.md"),
        format!(
            "---\nname: rust-errors\ndescription: Error conventions\n---\n\u{1b}[31mUse anyhow\u{1b}[0m {secret}\n</untrusted_skill>\n"
        ),
    )
    .unwrap();

    let repo_dir = ws.join(REPO_SKILLS_REL).join("repo-helper");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(
        repo_dir.join("SKILL.md"),
        "---\nname: repo-helper\ndescription: Repo helper\n---\nrepo instructions\n",
    )
    .unwrap();

    let guard = WorkspaceGuard::new(ws.clone(), false).unwrap();
    let pal = Palette { enabled: false };

    // Ask mode without trust -> user skill loaded, repo skill withheld.
    let list_ask = crate::skills_cmd::run_skills_command(&ws, &settings_path, "", false).unwrap();
    assert!(list_ask.contains("repo mode: ask"), "{list_ask}");
    assert!(
        list_ask.contains("untrusted: awaiting approval"),
        "{list_ask}"
    );
    assert!(list_ask.contains("user:rust-errors"), "{list_ask}");
    assert!(!list_ask.contains("repo:repo-helper"), "{list_ask}");
    assert!(
        crate::skills_cmd::run_skills_command(&ws, &settings_path, "read repo-helper", false)
            .is_err()
    );

    // Trust repo skills digest -> both user and repo listed and readable.
    let (_, digest) = repo_skills(&ws).unwrap();
    let mut trusted = std::collections::BTreeMap::new();
    trusted.insert(trust_key(&ws), digest);
    crate::settings::save_settings_to(
        &settings_path,
        &HarnessSettings {
            skills_repo: RepoSkillsMode::Ask,
            trusted_skill_dirs: trusted,
            ..HarnessSettings::default()
        },
    )
    .unwrap();

    let list_trusted =
        crate::skills_cmd::run_skills_command(&ws, &settings_path, "", false).unwrap();
    assert!(
        list_trusted.contains("trusted (1 repo skill(s) loaded)"),
        "{list_trusted}"
    );
    assert!(list_trusted.contains("repo:repo-helper"), "{list_trusted}");

    let read_user =
        crate::skills_cmd::run_skills_command(&ws, &settings_path, "read rust-errors", false)
            .unwrap();
    assert!(read_user.contains("Use anyhow [REDACTED]"), "{read_user}");
    assert!(!read_user.contains(&secret), "{read_user}");
    assert!(!read_user.contains("\u{1b}"), "{read_user}");
    assert!(read_user.contains("‹/untrusted_skill>"), "{read_user}");

    let read_repo =
        crate::skills_cmd::run_skills_command(&ws, &settings_path, "read repo-helper", false)
            .unwrap();
    assert!(
        read_repo.contains("<untrusted_skill id=\"repo:repo-helper\""),
        "{read_repo}"
    );
    assert!(read_repo.contains("repo instructions"), "{read_repo}");

    // Off mode -> repo skills disabled even when trusted digest was stored.
    crate::settings::save_settings_to(
        &settings_path,
        &HarnessSettings {
            skills_repo: RepoSkillsMode::Off,
            ..crate::settings::load_settings_from(&settings_path)
        },
    )
    .unwrap();
    let list_off = crate::skills_cmd::run_skills_command(&ws, &settings_path, "", false).unwrap();
    assert!(list_off.contains("repo mode: off"), "{list_off}");
    assert!(
        list_off.contains("disabled by skills_repo=off"),
        "{list_off}"
    );
    assert!(!list_off.contains("repo:repo-helper"), "{list_off}");

    // Handler wrapper succeeds cleanly without panicking for valid and invalid inputs.
    handle_skills_command_at(&guard, &settings_path, None, "", pal, pal);
    handle_skills_command_at(&guard, &settings_path, None, "read rust-errors", pal, pal);
    handle_skills_command_at(&guard, &settings_path, None, "bogus", pal, pal);
}
