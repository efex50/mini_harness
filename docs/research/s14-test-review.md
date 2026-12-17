<!-- synced_at: HEAD_AFTER_COMMIT -->
# S14 Test Review

## Method

This is a Phase 1 report only. No test or source file was changed. The review covers the `redesign` branch at `bf6f97d` and is a static screening of 2296 Rust test attributes across 264 files, including `cfg`-gated and e2e tests, plus 101 Lua test declarations. Test bodies were indexed, assertions were compared, duplicate patterns were grouped and coverage was checked against the S6 to S13 registries (`workspace_tools!`, `agent_tools!`, `server_ops!`, `register_backends!`, `register_account_families!`, `SETTINGS_DESCRIPTORS` and `main_events!`). Targeted source inspection backed each finding. Not every test was traced by hand and the findings come from source inspection.

Each finding is one row, including a group of duplicate sites. Multi-site rows list every location and every test name in the same order. For a deletion, only the first site is a target. For merges, preserve all distinct cases in the indicated group. All security freezes are preserved and no security test is deleted. Test names are Rust function names, or the exact test string for Lua declarations.

Categories

- **a** marks a tautological or vacuous check. The assertion compares a value with itself, inspects only the input or can never fail, so it does not exercise the behavior it names.
- **b** marks duplicated or overlapping coverage. Several sites assert the same contract and the review decides whether they guard distinct boundaries or should become one table.
- **c** marks a weak, ambiguous or environment-dependent check. A bare `is_err()`, a substring match, a fixed sleep, a skipped branch or shared process state lets a regression pass or makes the result flaky.

Verdicts

- **keep** means the overlap is intentional because each site protects a distinct contract.
- **strengthen** means the test stays and its assertion or fixture is tightened.
- **merge** means duplicate sites fold into one labeled table without losing a case.
- **rewrite** means the test design changes, for example by replacing a timing guess or shared environment state.
- **delete** means a strictly redundant test is removed and its coverage is already executed elsewhere.

## Summary

| crate | rust inventory | lua inventory | keep | strengthen | merge | rewrite | delete | total |
|---|---|---|---|---|---|---|---|---|
| `server` | 833 | 0 | 3 | 30 | 0 | 4 | 0 | 37 |
| `harness-agent` | 579 | 0 | 6 | 24 | 4 | 7 | 0 | 41 |
| `harness-core` | 332 | 0 | 2 | 37 | 3 | 0 | 0 | 42 |
| `client` | 180 | 101 | 0 | 1 | 0 | 2 | 0 | 3 |
| `worker` | 104 | 0 | 1 | 20 | 0 | 0 | 0 | 21 |
| `worker-lite` | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `harness-wire` | 30 | 0 | 1 | 0 | 0 | 0 | 0 | 1 |
| `repl-core` | 35 | 0 | 0 | 0 | 0 | 2 | 0 | 2 |
| `harness-diag` | 11 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `workflow-core` | 46 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `mini_harness` | 146 | 0 | 1 | 21 | 2 | 3 | 1 | 28 |
| **total** | 2296 | 101 | 14 | 133 | 9 | 18 | 1 | 175 |

The 101 Lua declarations belong to the `client` crate and are counted separately from its 180 Rust tests. Lua findings appear in the `client` table.

## Findings by crate

### `server`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/server/src/telegram/tests.rs:3796` | `forwarder_never_posts_buttons_to_notify_chats` | c | strengthen | F012 A `300` ms sleep before scanning for buttons can pass before the forwarder runs. Synchronize on processing the pending approval before checking Notify isolation. |
| `crates/server/src/telegram/tests.rs:3751` | `invalid_fleet_args_create_no_approval_and_no_card` | c | strengthen | F013 `from_millis(300)` cannot establish delivery has drained. Check the empty card set after a processing barrier. |
| `crates/server/src/telegram/tests.rs:3845` | `forwarder_dedups_card_per_chat` | c | strengthen | F014 `from_millis(200)` before counting cards can miss a delayed duplicate. Wait for both events to be processed. |
| `crates/server/src/ops/tests.rs:295` | `schemas_json_parity` | c | strengthen | F016 `legacy_main` calls main_agent/tools.rs:687, which forwards to the same `crate::ops::main_tool_schemas()` as the actual side. The Admin wrapper at admin/tools.rs:35 also forwards. Compare against independent frozen schemas, retaining the existing action checks. |
| `crates/server/src/admin/tools.rs:726`<br>`crates/server/src/ops/tests.rs:102` | `schemas_contain_only_three_admin_tools_and_no_server_shell_or_files`<br>`profile_names_parity` | b | keep | F017 Both pin `["admin_tokens", "admin_connections", "fleet", "inbox"]`. The schema test also excludes builtins and checks token guidance. The registry test covers optional profiles. Preserve both boundaries. |
| `crates/server/src/fleet/server/tests.rs:408` | `worker_different_nonce_live_old_returns_id_conflict` | c | strengthen | F023 `sleep(Duration::from_millis(30))` assumes w1 registered. Signal receipt of the first welcome before connecting the rival. |
| `crates/server/src/update/tests.rs:299` | `agent_cannot_start_a_source_update_on_a_dirty_tree` | c | strengthen | F024 Any spawn error on Git init hits `return`. Require Git in the designated job and isolate global configuration so the dirty-tree refusal actually runs. |
| `crates/server/src/telegram/render.rs:1513` | `markdown_pathological_inputs_render_fast_and_balanced` | c | rewrite | F057 `elapsed < ...from_millis(200)` depends on machine load. Keep tag balance in the suite and measure scaling separately. |
| `crates/server/src/telegram/render/markdown/tests_block.rs:687` | `pathological_inputs_are_fast` | c | rewrite | F058 `assert_fast` imposes `elapsed.as_millis() < 200` at line 53. Keep adversarial inputs and measure growth over sizes in a benchmark. |
| `crates/server/src/telegram/render/markdown/tests_inline.rs:597` | `pathological_inputs_render_in_linear_time` | c | rewrite | F059 `elapsed.as_millis() < 200` at one size cannot establish linear growth. Compare sizes and keep structural checks. |
| `crates/server/src/main_agent/tools.rs:2741`<br>`crates/server/src/main_agent/tools.rs:2839`<br>`crates/server/src/admin/tools.rs:1183` | `all_five_workspace_proxies_are_registered_and_advertised`<br>`main_schemas_include_proxies_and_ordinary_admin_schemas_do_not`<br>`admin_mcp_schema_profiles_expose_proxies_only_for_main` | b | keep | F060 Each checks `count, 1` for proxy names. Literal names, bare-name exclusion, Admin isolation and MCP profile wiring check different contracts. |
| `crates/server/src/main_agent/event_tests.rs:207`<br>`crates/server/src/main_agent/event_tests.rs:312`<br>`crates/server/src/main_agent/event_tests.rs:411` | `forwarder_passes_every_admin_kind_through_unchanged`<br>`fleet_events_forwarded_to_main_exactly`<br>`main_hub_never_subscribes_admin_events_tx` | b | keep | F113 `admin_events_receiver_count()` is zero after forwarding and across lifecycle transitions. Each observation protects a distinct opportunity for a subscription. |
| `crates/server/src/fleet/server/tests.rs:6237` | `s5_lease_ledger_resolution_and_recheck` | c | strengthen | F148 `with_lease_id("ls_ok")` precedes recording that lease. Test the missing task with a known lease to exclude unknown-ID rejection. |
| `crates/server/src/fleet/server/tests.rs:6464` | `s5_preflight_and_dispatch_over_scoped_v1_protocol_and_redaction` | a | strengthen | F149 `for rec in state.history.query(...)` succeeds on empty history. Require matching records and check the malformed responder received no execute call. |
| `crates/server/src/fleet/server/tests.rs:478` | `worker_different_nonce_dead_old_replaces` | c | strengthen | F150 `h1.await.unwrap().unwrap()` completes before reconnect, so the old worker is gone. Keep it registered but unresponsive and require replacement after ping failure. |
| `crates/server/src/fleet/server/tests.rs:268` | `exec_stream_delivers_all_output_before_finalizing` | c | strengthen | F151 `sleep` for 50 ms precedes the worker lookup. Wait for registration with a deadline. |
| `crates/server/src/fleet/server/tests.rs:1084` | `effective_tags_drive_selectors_and_token_scope` | c | strengthen | F152 `state.inventory.get` after abort checks stored tags only. Reconnect the same ID and verify the live selector and scope. |
| `crates/server/src/fleet/server/tests.rs:3813`<br>`crates/server/src/fleet/server/tests.rs:3855` | `approval_grace_ignores_stale_expired_entry`<br>`approval_grace_times_out_without_pending_approval` | b | strengthen | F153 Both accept any failure before `Duration::from_secs(2)`. Use a controlled clock to distinguish immediate errors from timeout for each approval state. |
| `crates/server/src/fleet/server/tests.rs:5839` | `s5_worker_target_authority_project_pinning_and_recheck` | c | strengthen | F154 `prepare_worker_call(...).is_err()` also accepts capability failure. Require each pinning or authorization rejection independently. |
| `crates/server/src/fleet/tokens/tests.rs:712` | `empty_cli_secrets_are_rejected_and_weak_ones_warned_g8` | a | strengthen | F155 `warn_if_weak_secret` is called without inspecting output. Capture a warning and assert that it omits the supplied value. |
| `crates/server/tests/skills_telegram_schedule_e2e.rs:85` | `links_from_a_project_into_main_skills_push_nothing` | c | strengthen | F156 `pushed_for_project(...).is_empty()` passes if discovery is broken. Include a valid project skill and require it alone. |
| `crates/server/src/fleet/server/tests.rs:4486` | `full_auto_ctl_exec_binds_server_exec_id_isolates_web_admin_and_expires_on_timeout` | c | strengthen | F157 Unbounded `while state.worker` and event receive loops may hang or spin on closure. Set a deadline and fail on closed streams. |
| `crates/server/src/fleet/server/tests.rs:4771` | `full_auto_pending_scope_grant_audits_only_after_apply_scope` | c | strengthen | F158 `while state.worker` can wait forever at line 4866. Bound readiness before asserting audit order. |
| `crates/server/src/fleet/server/tests.rs:5066` | `worker_knowledge_call_rpc_derives_project_from_task_and_enforces_isolation` | c | strengthen | F159 `let _ = state.projects.create` swallows setup failure. Require project creation and bound the worker readiness loop. |
| `crates/server/src/fleet/server/tests.rs:5418` | `knowledge_refresh_fetches_docs_from_remote_worker_via_files_rpc` | c | strengthen | F160 `while state.worker` at line 5554 has no deadline. Fail explicitly on registration timeout. |
| `crates/server/src/fleet/tokens/tests.rs:244` | `atomic_save_reload_and_unix_permissions_enforcement` | c | strengthen | F161 The 0644 case uses only `is_err()`. Require the permissions refusal and retain the successful private-file control. |
| `crates/server/src/fleet/tokens/tests.rs:960` | `activation_token_creation_requires_bounds_unless_debug_unlimited` | c | strengthen | F162 Bare `is_err()` checks conflate absent TTL, missing or zero uses and invalid tags. Verify the intended bound in each case. |
| `crates/server/src/fleet/tokens/tests.rs:1122` | `reactivation_token_and_frozen_revoked_and_legacy_enroll_checks` | c | strengthen | F163 `is_err()` cannot distinguish unlimited, multi-use and missing-TTL rejections. Assert each rule separately. |
| `crates/server/src/fleet/server/tests.rs:6385` | `s5_bound_dispatch_store_single_use_expiry_and_token_binding` | c | strengthen | F164 Repeated `take(...).is_err()` conflates wrong owner, missing, replay and expired records. Isolate each cause and verify consumption state. |
| `crates/server/src/update/tests.rs:539` | `completion_text_mentions_outcome_and_redacts` | c | strengthen | F165 `starts_with` and version checks cover outcomes without a sensitive input. Supply a synthetic marker on a rendered failure path and check masking. |
| `crates/server/src/fleet/webhooks.rs:359` | `hmac_matches_rfc4231_construction` | c | strengthen | F166 The known answer exercises `ring::hmac::sign` directly. The application signer gets prefix, length and inequality checks. Verify its exact output for a fixed timestamp and body. |
| `crates/server/src/fleet/webhooks.rs:462` | `rejects_private_targets_and_unknown_events` | c | strengthen | F167 `is_err()` on the `nope` event can pass on URL validation alone. Start with an accepted URL and require the event error. |
| `crates/server/src/fleet/scheduler.rs:669` | `package_commands_are_validated` | c | strengthen | F168 `pkg(...).is_err()` can hide the wrong validation path. Distinguish flag injection, shell syntax and unsupported digest cases. |
| `crates/server/src/bugs/autofix.rs:565` | `autofix_prompt_build_is_deterministic` | c | strengthen | F172 `std::ptr::eq` on the prefix checks storage identity. Retain the build equality and verify stable rendered content independently of caching. |
| `crates/server/src/admin/agent/audit_tests.rs:253` | `approval_decisions_are_audited_with_summary` | c | strengthen | F173 `let req_id = loop` polls pending approvals every 10 ms without a deadline. Bound registration so a missing approval fails promptly. |
| `crates/server/src/admin/agent/audit_tests.rs:301` | `approval_cancelled_by_reset_is_audited_as_cancelled` | c | strengthen | F174 `pending_approvals` polling at 312–324 has no deadline. Require registration within a timeout before resetting. |
| `crates/server/src/admin/bulk.rs:1259` | `cancel_marks_queued_rows_cancelled_without_running` | c | rewrite | F175 `for _ in 0..100` can fall through before w1 is running. Require that precondition before cancelling and verify final success and cancellation counts together. |

### `harness-agent`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/harness-agent/src/acp/callbacks.rs:2695`<br>`crates/harness-agent/src/acp/permission_class.rs:474` | `plan_allowed_harness_calls`<br>`plan_allowed_harness_calls` | b | strengthen | F015 Identical seven `is_plan_allowed_harness_call` checks call the same helper imported at callbacks.rs:2439. Keep the classifier matrix and exercise the callback boundary with those cases. |
| `crates/harness-agent/src/accounts/family.rs:334`<br>`crates/harness-agent/src/accounts/tests.rs:4289` | `db_codec_and_registry_parity`<br>`family_registry_ids_match_serde_clap_and_db_codec_without_collisions` | b | keep | F018 Both check `value_variants()` and unique IDs. The registry exercises rejected DB strings, while the S11 freeze independently pins literal IDs, Serde and Clap. |
| `crates/harness-agent/src/tools/mod.rs:345`<br>`crates/harness-agent/src/tools/mod.rs:175` | `tool_schemas_cover_all_tools`<br>`agent_inventory_preserves_names_order_and_schema_surfaces` | b | keep | F019 Both check `subagent` and `fleet` in default schemas. The former checks the ordered combined surface and fields, the latter access, offers and collisions. |
| `crates/harness-agent/src/tools/subagent_broker/tests.rs:150` | `full_slots_queue_instead_of_failing` | c | rewrite | F020 `!waiter.is_finished()` after 50 ms also holds if the task never ran. Poll admission to Pending with the slot held before releasing it. |
| `crates/harness-agent/src/tools/subagent/tests.rs:898` | `advisor_runtime_shutdown_without_session_is_noop` | a | rewrite | F021 `rt.shutdown().await` is the sole exercise after construction. Require bounded, repeatable shutdown with no session or broker activity. |
| `crates/harness-agent/src/accounts/tests.rs:1114` | `refresh_skips_disabled_and_missing_stores` | a | rewrite | F039 All three `refresh_idle_accounts(&store, 0)` checks get the unconditional zero from accounts/usage.rs:1518 before selection. Inject a fake probe and assert the enabled and skipped sets without launching providers. |
| `crates/harness-agent/src/accounts/tests.rs:1481` | `refresh_quota_cache_is_a_noop_in_tests` | c | strengthen | F040 An absent `quota.json` can also follow a skipped fetch. Count provider attempts and require zero. |
| `crates/harness-agent/src/accounts/tests.rs:188` | `all_cooled_error_names_the_earliest_reset` | c | strengthen | F041 `contains("earliest cooldown reset at unix")` accepts the later reset too. Fix the clock and require the minimum timestamp. |
| `crates/harness-agent/src/accounts/tests.rs:2930` | `weighted_explain_and_format_mentions_weights` | a | strengthen | F042 `text.contains(name)` for both `a` and `b` succeeds on the required `cache_robin` heading alone. Assert rendered rows and weights. |
| `crates/harness-agent/src/accounts/tests.rs:1301` | `quota_score_disabled_counts_as_zero_and_detail_is_skipped` | c | strengthen | F043 `qb("DeepSeek Balance", None)` still lacks a percentage after relabeling. Use a scorable value with and without the detail marker. |
| `crates/harness-agent/src/accounts/tests.rs:669` | `agy_json_keeps_model_groups_and_orders_windows` | c | strengthen | F044 `response` and `groups` contain matching values. Give them conflicting data and assert the structured result wins. |
| `crates/harness-agent/src/accounts/tests.rs:3085` | `plan_account_launch_with_store_scrubs_env_and_handles_agy_bwrap_policy` | c | strengthen | F045 `if bwrap_available` selects one policy branch per host. Control both capability outcomes and use a temporary home. |
| `crates/harness-agent/src/accounts/chatgpt.rs:494` | `read_limits_rejects_wrong_id_rpc_error_eof_and_oversize` | c | strengthen | F046 `FetchFailure::Parse` could reflect a missing result in the server-request case. Isolate the invalid frame and test the last accepted frame count. |
| `crates/harness-agent/src/agy_store/gc.rs:1147` | `safe_trash_and_execute_gc_reject_unsafe_ids_symlinks_and_personal_dir` | c | strengthen | F047 `safe_trash_path(&accounts_root, &simulated_personal, …).is_err()` conflates personal directory and outside-root guards. Isolate each path and reason. |
| `crates/harness-agent/src/backends/codex/sandbox.rs:842` | `rejects_unsafe_inputs` | c | strengthen | F048 `i.workspace = PathBuf::from("/home/u")` keeps stale workspace arguments. Align them and verify the unsafe-workspace reason. |
| `crates/harness-agent/src/settings/role_candidates.rs:766` | `file_commands_and_migrate_round_trip` | a | strengthen | F049 `settings.role_candidates["coder"].len()` rechecks the immutable input. Immediately reload the migrated file and compare both entries in order. |
| `crates/harness-agent/src/settings/role_candidates.rs:719` | `corrupt_json_fails_open_with_visible_warning` | c | strengthen | F050 `apply_role_candidates_file_command(...).is_err()` misses a write before failure. Compare the corrupt bytes before and after. |
| `crates/harness-agent/src/settings.rs:1819` | `opencode_role_command_and_default_backend` | c | strengthen | F051 `default-backend opencode-acp` follows `opencode`. Start from a different backend so a no-op cannot pass. |
| `crates/harness-agent/src/settings.rs:1589` | `format_transcript_respects_budget_and_utf8_boundaries` | c | strengthen | F052 `chars().count() <= 20` with prefix and suffix permits only `USER: ...`. Assert retained multibyte text. |
| `crates/harness-agent/src/settings/schema.rs:1369`<br>`crates/harness-agent/src/settings/schema.rs:1264` | `neovim_ui_schema_contains_no_forbidden_terms`<br>`surface_inventories_and_defaults_are_frozen` | b | strengthen | F053 `schema.len(), 11` repeats the frozen inventory size but misses same-size substitutions. Check the exposed keys against the frozen list and retain forbidden-term checks. |
| `crates/harness-agent/src/accounts/weight.rs:891`<br>`crates/harness-agent/src/accounts/tests.rs:2497` | `priority_and_quota_factors`<br>`weighted_priority_factor_and_quota_factor_basics` | b | merge | F054 Both cover `priority_factor(100)`, `quota_factor(None)`, minimum and floor. Table them with both zero-window variants. |
| `crates/harness-agent/src/accounts/weight.rs:947`<br>`crates/harness-agent/src/accounts/tests.rs:2583` | `urgency_is_neutral_without_data_and_capped`<br>`weighted_urgency_boost_neutral_and_capped` | b | merge | F055 Both check `urgency_boost` with absent data and capped boosts. Table the reset cases, including exact expiry, relaxed and disabled boost. |
| `crates/harness-agent/src/backends/codex.rs:120`<br>`crates/harness-agent/src/backends/catalog.rs:224`<br>`crates/harness-agent/src/backends/catalog.rs:185` | `preset_round_trip`<br>`preset_display_serde_and_clap_round_trip`<br>`aliases_and_role_ids_match_without_cross_provider_collisions` | b | merge | F056 `["codex", "codex-acp"]` repeats provider alias parsing and canonical display. Add the lowercase alias to the catalog matrix while retaining normalized input coverage. |
| `crates/harness-agent/src/tools/subagent_pool.rs:741` | `pool_ttl_zero_closes_immediately_and_ttl_reaps` | c | rewrite | F098 `sleep` for 150 ms after a 30 ms TTL guesses when the reaper ran. Wait for eviction with a deadline. |
| `crates/harness-agent/src/tools/subagent_pool.rs:841` | `recycling_discard_death_and_idle_reaping` | c | rewrite | F099 `sleep` for 120 ms assumes reaping completed for a 20 ms TTL. Observe the idle removal directly. |
| `crates/harness-agent/src/tools/subagent_pool.rs:876` | `max_pool_size_evicts_idle_processes_first` | c | rewrite | F100 `sleep` for 10 ms precedes the old process kill count. Await the asynchronous kill notification. |
| `crates/harness-agent/src/skills/parse.rs:340`<br>`crates/harness-agent/src/skills/tests.rs:77` | `rejects_malformed_frontmatter`<br>`hostile_or_sloppy_frontmatter_is_rejected` | b | keep | F101 Both call `parse_skill` on `tier: main`, `name: a` duplicates and `max_bytes: 0`. Keep the distinct encoding, header-size and excessive-list cases. |
| `crates/harness-agent/src/tools/subagent/tests.rs:671` | `max_timeout_env_overrides_settings_default` | c | rewrite | F125 `set_var(MAX_TIMEOUT_ENV, …)` changes shared process state. Exercise the resolver with an explicit value or use a child environment. |
| `crates/harness-agent/src/acp/callbacks.rs:2712`<br>`crates/harness-agent/src/acp/permission_class.rs:491` | `fleet_read_only_classification`<br>`fleet_read_only_classification` | b | strengthen | F138 Both call `is_fleet_call_read_only` for list, ls and read. Exercise actual requests at the callback, retaining the extended classifier table. |
| `crates/harness-agent/src/acp/permission_class.rs:591` | `resolver_prefers_request_fields_over_cache_when_present` | a | strengthen | F139 `resolve_permission_request(&tool_call, None)` never receives the constructed stale entry. Check conflict handling at the caller with a populated cache. |
| `crates/harness-agent/src/acp/permission_class.rs:781`<br>`crates/harness-agent/src/acp/permission_class.rs:896`<br>`crates/harness-agent/src/acp/permission_class.rs:1215`<br>`crates/harness-agent/src/acp/permission_class.rs:930` | `plan_table`<br>`plan_never_prompts`<br>`subagent_in_ask_and_auto_all`<br>`harness_permission_parity_by_tool_mode_and_child_session` | b | keep | F140 The mode matrix repeats Plan and child permission cases. Keep dedicated invalid numeric inputs and the no-prompt invariant. |
| `crates/harness-agent/src/acp/permission_class.rs:1404`<br>`crates/harness-agent/src/acp/callbacks.rs:3769` | `codex_id_only_nested_calls_classify_through_single_classifier`<br>`codex_id_only_nested_fleet_and_subagent_follow_unified_classifier` | b | keep | F141 Both cover nested fleet read/edit and child ask/bogus decisions. Preserve classifier and handler boundaries. |
| `crates/harness-agent/src/acp/pool_tests.rs:147` | `session_cap_of_one_spawns_a_second_process` | c | strengthen | F142 `!process_pool().is_empty()` can be satisfied by unrelated tests. Check the specific pool key alongside the PID checks. |
| `crates/harness-agent/src/acp/pool_tests.rs:192` | `fork_failure_falls_back_to_the_static_primer_prefix` | c | strengthen | F143 `fork_fallbacks() > before` can count an unrelated fallback. Assert a session-specific increment. |
| `crates/harness-agent/src/acp/pool_tests.rs:215` | `subagent_runs_reuse_processes_and_report_turns_and_cache_hits` | c | strengthen | F144 `cache_read` of at least 240 on a global tracker can include earlier runs. Assert the selected sessions’ usage. |
| `crates/harness-agent/src/acp/pool_tests.rs:121` | `warm_process_is_reused_and_shared_between_sessions` | c | strengthen | F145 `pid_of(&echo(&fourth, ...))` can match below capacity without proving slot release. Fill all slots first and check capacity before and after dropping. |
| `crates/harness-agent/src/acp/pool_tests.rs:305`<br>`crates/harness-agent/src/acp/pool_tests.rs:338`<br>`crates/harness-agent/src/acp/pool_tests.rs:365`<br>`crates/harness-agent/src/acp/tests/descriptor_offers.rs:28` | `web_tools_follow_the_project_policy_and_the_session_kind`<br>`scope_request_is_only_offered_to_sessions_that_can_act_and_escalate`<br>`tg_reply_extra_tools_requires_sink_and_respects_mcp_flags`<br>`project_and_session_offers_keep_their_order_and_plan_rules` | b | keep | F146 `session_extra_tools` overlaps Plan, web, scope and Telegram checks. Preserve resource-specific denials and combined descriptor ordering. |
| `crates/harness-agent/src/capabilities.rs:122`<br>`crates/harness-agent/src/capabilities.rs:138`<br>`crates/harness-agent/src/capabilities.rs:151`<br>`crates/harness-agent/src/capabilities.rs:162`<br>`crates/harness-agent/src/capabilities.rs:174` | `gemini_and_agy_default`<br>`claude_models`<br>`openai_models`<br>`vl_models`<br>`text_only_models` | b | merge | F147 Repeated `MediaCapabilities::for_model` comparisons differ by backend, model and expected flags. Use a labeled table including default and text-only cases. |
| `crates/harness-agent/src/tools/scope.rs:430` | `net_arguments_are_validated_without_clamping` | c | strengthen | F169 `ask(&g, raw.clone()).await.is_err()` accepts later approval failure. Match the TTL and reason validation failures separately. |
| `crates/harness-agent/src/tools/web.rs:80` | `policy_off_denies_both_tools_before_any_network_use` | c | strengthen | F170 `contains("network policy is off")` does not observe network use. Count attempted calls and require zero alongside the denial. |
| `crates/harness-agent/src/tools/inbox.rs:146` | `rejects_invalid_or_missing_action` | c | strengthen | F171 `run_inbox(...).is_error` accepts identical failures for missing and unknown actions. Verify the action-specific diagnostic. |

### `harness-core`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/harness-core/src/tools/shell.rs:2635` | `bwrap_args_include_rust_toolchain_when_present` | c | strengthen | F022 A missing `HOME` returns and `!dir.is_dir()` skips both checks on bare hosts. Use a controlled home with present and absent toolchain paths. |
| `crates/harness-core/src/proxy_proto.rs:652`<br>`crates/harness-core/src/proxy_proto.rs:663` | `valid_v1_tcp4_is_accepted`<br>`valid_v1_tcp6_is_accepted` | b | merge | F033 Both append `PAYLOAD`, call `accept_header` and compare address and remainder. Table the peer, header and expected address, retaining both families. |
| `crates/harness-core/src/tools/shell.rs:2848` | `network_modes_share_identical_filesystem_args` | a | strengthen | F069 `full` appends `build_bwrap_fs_args` itself in both branches. Compare the actual command arguments assembled by production, preserving prefix and mask checks. |
| `crates/harness-core/src/tools/shell.rs:2814` | `confined_shell_with_grants_never_runs_unsandboxed` | c | strengthen | F070 `sandbox.contains("bwrap")` checks a label and drops the command. Inspect the executable and confinement arguments. |
| `crates/harness-core/src/tools/shell.rs:3142` | `bwrap_masks_workspace_secret_files_and_dirs` | c | strengthen | F071 `if !caps.available` returns success without live coverage. In a capable job assert empty reads inside the sandbox before redaction, with a readable control. |
| `crates/harness-core/src/tools/shell.rs:3094` | `absent_protected_skill_dirs_are_ro_bound_and_unwritable_in_bwrap` | c | strengthen | F072 `rc1=1` and `rc2=1` can reflect missing directories. Require present mount points and attempted writes under an available sandbox. |
| `crates/harness-core/src/tools/shell.rs:2936` | `masked_data_dirs_includes_telegram_and_accounts_from_xdg` | c | strengthen | F073 `set_var("XDG_DATA_HOME", …)` and removal of the account override affect concurrent environment readers. Move the fixture into a child. |
| `crates/harness-core/src/tools/shell.rs:2186` | `streaming_shell_caps_output_with_gap_and_supports_cancel_and_timeout` | c | strengthen | F074 `out.len() <= 8192` permits an empty forward with everything counted as a gap. Drain actively, require the expected bytes and signal readiness before cancellation. |
| `crates/harness-core/src/tools/shell.rs:2261` | `streaming_shell_rejects_cwd_outside_workspace` | c | strengthen | F075 `assert!(err.is_err())` accepts a launcher error even if the path escaped. Require the workspace denial. |
| `crates/harness-core/src/tools/shell.rs:2548` | `terminal_manager_kill_stops_running_process` | c | strengthen | F076 `data.exit_status.is_some()` also holds after normal completion of `sleep 10`. Establish liveness and check termination by kill. |
| `crates/harness-core/src/tools/shell.rs:2283`<br>`crates/harness-core/src/tools/shell.rs:2423` | `run_shell_captures_output_and_enforces_timeout`<br>`run_shell_preserves_partial_output_on_timeout` | b | merge | F077 Both use `contains("timed out")` for the same run_shell timeout. Retain successful capture and the stronger partial-output case with a readiness signal before the deadline. |
| `crates/harness-core/src/tools/shell_chain.rs:800` | `live_chain_tracks_cwd_and_refuses_to_leave_the_workspace` | c | strengthen | F078 `cd sub && git --version` relies on host Git and produces the same version if cd is ignored. Use a controlled command that reports its directory. |
| `crates/harness-core/src/tools/browser.rs:740` | `grants_respect_ttl_actions_holder_and_ceilings` | a | strengthen | F079 `expired.expires_at = Instant::now()` only changes a local copy after revocation. Expire an installed grant and exercise lookup and consumption. |
| `crates/harness-core/src/tools/browser.rs:881` | `typed_secrets_and_missing_grants_never_reach_the_driver` | c | strengthen | F080 `expect_err("secret")` accepts any rejection. Check the outbound-secret rejection and live session before revoking. |
| `crates/harness-core/src/tools/browser.rs:899` | `images_are_checked_and_violations_stop_the_container` | c | strengthen | F081 `fake_session` has no container process. `!session.is_running()` can only show driver removal. Observe cleanup via a hook or integration test. |
| `crates/harness-core/src/tools/container.rs:751` | `git_and_harness_state_are_masked_with_tmpfs` | c | strengthen | F082 `for rel in MASKED_PATHS` derives expectations from production. Pin the required .git and .mini_harness targets independently. |
| `crates/harness-core/src/tools/container.rs:774` | `protected_files_are_masked_with_dev_null` | c | strengthen | F083 `MASKED_PATHS` drives fixture creation and assertions. A deleted entry vanishes on both sides. Use literal protected targets. |
| `crates/harness-core/src/tools/container.rs:791` | `symlinked_protected_paths_are_rejected` | c | strengthen | F084 `err.contains(rel)` only matches a path fragment from `MASKED_PATHS`. Create independent symlink fixtures and require the specific refusal. |
| `crates/harness-core/src/tools/container.rs:667` | `built_flags_are_fixed_and_free_of_dangerous_tokens` | c | strengthen | F085 `a.contains(needle)` can reject a valid temporary mount under /home. Compare parsed mount sources to the controlled fixture paths. |
| `crates/harness-core/src/tools/mod.rs:1208` | `role_candidates_json_is_write_protected_even_with_allow_outside` | c | strengthen | F086 The override also ends in `main_agent/role_candidates.json`. Use an unrelated basename to distinguish environment protection from suffix matching. |
| `crates/harness-core/src/tools/mod.rs:1500` | `scope_rejects_dangerous_paths_for_every_origin` | c | strengthen | F087 `got.is_err()` accepts nonexistence for absent .ssh and .aws targets. Create them in a temporary home and verify policy-specific denials. |
| `crates/harness-core/src/tools/mod.rs:1165` | `accounts_dir_is_denied_to_guards` | c | strengthen | F088 `EnvGuard::set` changes process-wide paths for readers outside the test mutex. Use a child environment and preserve all accounts denials. |
| `crates/harness-core/src/tools/mod.rs:1243` | `telegram_dir_is_denied_to_guards` | c | strengthen | F089 `EnvGuard::set("XDG_DATA_HOME", &base)` also affects concurrent readers. Exercise the guard in a process with isolated paths. |
| `crates/harness-core/src/tools/secrets.rs:1063` | `checked_masks_still_fail_on_unreadable_subdirectory` | c | strengthen | F090 `if unreadable` encloses all behavior checks. Use a controlled permission failure so privileged runs cannot silently pass. |
| `crates/harness-core/src/tools/secrets.rs:1339`<br>`crates/harness-core/src/tools/workspace/tests.rs:587` | `tools_refuse_secret_files_and_ls_shows_names_only`<br>`secret_files_stay_denied_to_search_and_edit_but_listed_by_ls` | b | strengthen | F091 Both cover listing and denial through different entry points. In the direct test `query: Some("SECRET".into())` misses the custom DB_PASS line even unfiltered. Use matching markers and retain both layers. |
| `crates/harness-core/src/tools/edit.rs:772` | `edit_supports_atomic_multi_edits_and_overwrite_with_context_diff` | c | strengthen | F092 `failed.is_err()` and `contains("alpha")` allow a different failure or partial damage. Verify the second edit failed and compare all original bytes. |
| `crates/harness-core/src/tools/ls.rs:227` | `ls_sorts_dirs_first_respects_hidden_depth_and_limit` | c | strengthen | F093 `alpha/` sorts before `beta.txt` even without directory priority. Use a file that sorts before the directory. |
| `crates/harness-core/src/tools/search.rs:1071` | `search_glob_and_grep_modes` | c | strengthen | F094 `*.rs` and `src/**/*.rs` have the same visible matches. Add a Rust file outside src and assert different result sets. |
| `crates/harness-core/src/tools/web/egress_proxy.rs:356` | `private_targets_other_ports_and_methods_are_refused` | c | strengthen | F095 A dial error and a policy denial can both produce `403`. Inject a recording dialer and assert no forbidden connection attempts. |
| `crates/harness-core/src/tools/web/egress_proxy.rs:381` | `tunnel_relays_and_enforces_the_byte_budget` | c | strengthen | F096 The fake upstream returns `pong` for any four bytes. Verify it received ping and that a live over-budget write never arrives. |
| `crates/harness-core/src/tools/web/fetch.rs:168` | `redirects_are_revalidated_and_bounded` | c | strengthen | F097 `serve` ignores the requested URL. Capture both transport URLs so reporting a new final_url while refetching the original fails. |
| `crates/harness-core/src/tools/mod.rs:1372`<br>`crates/harness-core/src/tools/workspace/tests.rs:712` | `scope_grant_smoke`<br>`edit_spends_a_single_use_write_grant_exactly_once` | b | keep | F115 `execute_core_tool` exercises a single-use edit at both sites. Preserve the scope flow and the registry check of file contents and the second call. |
| `crates/harness-core/src/tools/workspace/tests.rs:94`<br>`crates/harness-core/src/tools/workspace/tests.rs:655` | `remote_inventory_uses_unique_static_names`<br>`remote_validators_reject_semantic_errors_and_injected_keys` | b | keep | F116 `"exec_id": "injected"` on read repeats one rejection. Preserve the inventory checks and the broader invalid-key matrix. |
| `crates/harness-core/src/tools/workspace/tests.rs:135` | `read_schema_matches_wire_contract` | c | strengthen | F117 `remove("maximum").and_then(...)` conflates missing and nonnumeric limits. Require an absent offset maximum and typed limits elsewhere. |
| `crates/harness-core/src/tools/workspace/tests.rs:477` | `cli_ls_and_edit_match_legacy_flags` | c | strengthen | F118 `let mcp: EditArgs = serde_json::from_value(...)` checks decoding only. Dispatch a valid missing-file edit through LocalMcp and assert no file is created. |
| `crates/harness-core/src/tools/workspace/tests.rs:629` | `shell_rejects_unsandboxed_calls_under_confinement` | c | strengthen | F119 `assert!(bad_cwd.is_error)` accepts unrelated errors. Check the missing-directory reason separately from the sandbox denial. |
| `crates/harness-core/tests/tool_output_limits.rs:8` | `custom_tool_output_limits_apply` | c | strengthen | F120 `contains("byte output cap reached")` and the truncation marker miss incorrect limits. Verify the 128-byte read cap and retained 16-character search prefix. |
| `crates/harness-core/src/tools/web/fetch.rs:217` | `binary_oversized_compressed_and_challenge_responses` | c | strengthen | F121 Two `result.is_err()` checks cannot distinguish the body cap from compression refusal. Match each reason using comparable content types. |
| `crates/harness-core/src/tools/web/search.rs:330` | `search_wraps_results_and_reports_challenges` | c | strengthen | F122 `out.matches(...).count()` can equal one if the injected snippet disappears. Check that escaped text survives and secret queries make no transport call. |
| `crates/harness-core/src/tools/web/search.rs:352` | `searxng_is_used_when_configured` | a | strengthen | F123 Both callbacks call `record(u)` and return the same response. Distinguish the transports and require only the configured callback. |
| `crates/harness-core/src/tools/web/ssrf.rs:530` | `resolver_runs_once_and_mixed_answers_are_refused` | c | strengthen | F124 `.expect("pinned")` still depends on host interfaces after stubbing DNS. Supply a deterministic interface set. |
| `crates/harness-core/src/tools/shell.rs:2585`<br>`crates/harness-core/src/tools/shell.rs:2593` | `resolve_worktree_git_dirs_reads_gitdir_and_commondir`<br>`resolve_worktree_git_dirs_handles_relative_gitdir_and_plain_repos` | b | merge | F135 Both expect `[linked, common]` from `resolve_worktree_git_dirs`. Table absolute and relative pointers and retain the plain-repository control. |

### `client`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/client/src/nvim_launcher.rs:1155` | `headless_nvim_loads_runtime` | c | rewrite | F025 `output().is_err()` prints “skipping” and returns success on any launch failure. Make Neovim explicit in the headless job and fail unexpected spawn errors. |
| `crates/client/nvim/tests/run.lua:733` | `debug: trims at 20000 lines` | c | strengthen | F136 Both `<= 20000` checks accept an empty buffer and record list. Assert exact retained lengths and matching first and last entries. |
| `crates/client/nvim/tests/run.lua:2328` | `init: MhSessions / <Space>h list, preview, resume here and in a new tab` | c | rewrite | F137 `settle()` uses `vim.wait(50, ...)` with an always-false condition. Trigger another lookup for the same session and synchronize with the debounce before checking preview reuse. |

### `worker`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/worker/src/fleet/worker/tests.rs:2214` | `exec_approval_times_out_to_deny` | c | strengthen | F001 `&peer` sends to the worker while `peer_rx` listens on the peer (2055–2088). `!approved` also accepts immediate RPC failure and the holder timeout is discarded. Send from the worker and require receipt and a pending request through the deadline. |
| `crates/worker/src/fleet/worker/tests.rs:3318` | `signed_policy_updates_only` | c | strengthen | F002 `rpc_err` on a payload-only object can fail decoding. Use a complete envelope with an invalid signature and check unchanged policy. A blocked read under the replacement policy alone cannot prove lease revocation. |
| `crates/worker/src/fleet/worker/tests.rs:3376` | `without_policy_actions_and_leases_are_refused` | c | strengthen | F003 All three `rpc_err` strings go unused, including the update with `{}`. Submit valid requests and check missing-policy refusals. |
| `crates/worker/src/fleet/worker/tests.rs:410` | `auto_read_worker_refuses_shell_and_edit_even_with_permission_override` | c | strengthen | F004 `refused_by_permission` accepts two substrings across ACP builds. `echo pwned` leaves no trace. Use a temporary marker command and verify its absence alongside `evil.txt` under both features. |
| `crates/worker/src/fleet/worker/tests.rs:532` | `injected_cwd_and_allow_outside_are_ignored` | a | strengthen | F005 The run-task branch stops at `assert_eq!(parsed_run.task_id, "t1")`. Exercise the effective workspace with the injected override. Keep the live read checks. |
| `crates/worker/src/fleet/worker/tests.rs:3090` | `policy_denies_free_access_and_gates_paths_with_leases` | c | strengthen | F006 `rpc_err` on `sessions/list` can accept an unsupported method in ACP-less builds. Distinguish that result from local-policy refusal and check the stolen lease denial. |
| `crates/worker/src/fleet/worker/tests.rs:3500` | `escalation_stays_below_the_local_ceiling` | c | strengthen | F007 `server.abort()` does not observe responder assertion failures. Record requests, join the responder and check only the permitted escalation arrived. |
| `crates/worker/src/fleet/worker/tests.rs:2486` | `scoped_tool_rejects_invalid_frames_and_respects_allowlist` | c | strengthen | F008 `blocked["isError"]` alone can reflect invalid arguments. Check disabled-tool refusal with a valid allowed control. |
| `crates/worker/src/fleet/worker/tests.rs:2533` | `scoped_tool_preflight_preserves_exact_lease_and_execution_spends_one_use` | c | strengthen | F009 `isError` leaves the wrong-task, exhausted and revoked cases ambiguous. Match their failure reasons and tie returned bytes to the successful concurrent response. |
| `crates/worker/src/fleet/worker/tests.rs:3412` | `scope_grant_respects_local_ceiling_and_is_audited` | c | strengthen | F010 `rpc_err` for each bad grant and one `contains("scope_denied")` across the log miss individual audit omissions. Correlate each denial with its grant. |
| `crates/worker/src/fleet/worker/tests.rs:3761` | `worker_lite_rejects_acp_tools_and_enforces_read_policy` | c | strengthen | F011 `out.contains("secret")` can match a path alone. Require the secret-file refusal and absence of protected contents. |
| `crates/worker/src/install.rs:371` | `install_and_uninstall_in_temp_dirs` | a | strengthen | F028 `cfg(not(unix))` supplies literal `0o600` to `assert_eq!(mode, 0o600)`. Scope the mode assertion to Unix and preserve platform-independent token checks. |
| `crates/worker/src/platform/linux.rs:191` | `install_and_uninstall_unit_file_in_temp_dir` | c | strengthen | F029 `install_unit_file(&path, &unit, true)` checks only the returned path after a real install. Dry-run different content and verify original bytes remain. |
| `crates/worker/src/platform/macos.rs:318` | `plist_install_and_uninstall_are_testable_in_temp_dirs` | c | strengthen | F030 `assert_eq!(dry, path)` passes if dry-run recreates the removed plist. Assert the path stays absent. |
| `crates/worker/src/update.rs:625` | `read_artifact_prefers_explicit_bytes_and_file_uri` | c | strengthen | F031 `Some(&b64), None` never competes with a supplied path. Provide distinct path and inline contents and check precedence. |
| `crates/worker/src/fleet/pty.rs:355` | `pty_environment_is_cleared` | c | strengthen | F032 `std::env::set_var` leaves a process-wide sentinel in parallel tests. Supply it to an isolated child instead. |
| `crates/worker/src/fleet/worker/tests.rs:4060` | `worker_tg_sink_sends_resolves_times_out_and_cleans_up` | c | strengthen | F034 `sleep` for 15 ms then `let _ = handle.await` accepts normal completion. Observe the pending request, abort and require cancellation plus cleanup. |
| `crates/worker/src/fleet/worker/tests.rs:4457` | `execute_fleet_task_failover_closes_old_conn_and_retries_transient_busy` | c | strengthen | F035 `first_conn_closed.load` after success misses ordering regressions. Observe closure when the replacement connects. |
| `crates/worker/src/fleet/worker/tests.rs:909` | `remote_shell_detach_ring_buffer_and_reattach` | c | strengthen | F036 `sleep` for 50 ms assumes detach completed. Wait for acknowledgement and use replay markers that cannot come from echoed input. |
| `crates/worker/src/fleet/worker/tests.rs:3574`<br>`crates/worker/src/fleet/worker/tests.rs:3592`<br>`crates/worker/src/fleet/worker/tests.rs:3602`<br>`crates/worker/src/fleet/worker/tests.rs:3652` | `advertised_tools_defaults_to_worker_toolset`<br>`advertised_tools_respects_explicit_allow_tools`<br>`advertised_tools_matches_descriptor_surface_and_lite_subset`<br>`advertised_tools_from_enforces_compiled_surface_for_lite_and_full` | b | keep | F037 `advertised_tools(&cfg)` overlaps the descriptor checks. Literal defaults, explicit allowlist ordering and the simulated full and lite subsets remain independent safeguards. |
| `crates/worker/src/fleet/pty.rs:375` | `confined_pty_uses_bwrap_or_fails_closed` | c | strengthen | F038 `p.sandbox.starts_with("bwrap")` accepts a child that exits immediately. Demonstrate an operational confined shell and verify the unavailable case separately. |

### `worker-lite`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|

No findings were recorded for `worker-lite` in this review.

### `harness-wire`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/harness-wire/tests/main_event_fixtures.rs:256`<br>`crates/harness-wire/tests/main_event_fixtures.rs:291` | `every_sample_round_trips_through_the_typed_body`<br>`frame_round_trips_for_every_sample` | b | keep | F114 `samples()` drives both loops. The typed payload comparison freezes body data, while `back.body()` covers the serialized event frame. |

### `repl-core`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `crates/repl-core/src/core.rs:683` | `immediate_commands_run_and_rejected_ones_do_not_while_busy` | c | rewrite | F026 `format!("{fx:?}").contains("cannot run during a turn")` searches all debug output. Match the rejection event and its message, including the separate unknown-command case. |
| `crates/repl-core/src/core.rs:901` | `submit_now_and_drop_queued_handle_cap_and_slash_policies` | c | rewrite | F027 `format!("{fx:?}")` can find the text in an unrelated effect. Match the rejection event for SubmitNow and retain the cancellation and queue checks. |

### `harness-diag`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|

No findings were recorded for `harness-diag` in this review.

### `workflow-core`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|

No findings were recorded for `workflow-core` in this review.

### `mini_harness`

| file:line | test | category | verdict | reason |
|---|---|---|---|---|
| `src/main.rs:4257`<br>`src/main.rs:3903`<br>`src/main.rs:4459`<br>`src/main.rs:4501` | `clap_command_tree_is_valid`<br>`root_cli_parses_and_validates_account`<br>`docs_check_subcommand_parses`<br>`sessions_subcommand_is_wired_into_root_cli` | b | delete | F061 Delete only the first test. Its entire body is `Cli::command().debug_assert()` already executed at lines 3906, 4460 and 4502. Preserve command-tree validation and all parser cases. |
| `src/main.rs:4501`<br>`src/sessions_cli.rs:618` | `sessions_subcommand_is_wired_into_root_cli`<br>`sessions_cli_arg_parsing` | b | merge | F062 Both parse `prune --legacy --account efe-gemini --dry-run` and compare the Prune value. Keep this case through the root parser and the other sessions cases. |
| `tests/e2e_acp_and_remote.rs:596` | `server_config_can_be_constructed` | a | rewrite | F063 `let _ = ServerConfig { … }` and `let _ = run_server` only check public access at compile time. Preserve that check without a Tokio runtime and exercise a real startup result. |
| `tests/token_auth_e2e.rs:395` | `run_server_with_state_shares_admin_core_and_disconnects_single_conn` | c | strengthen | F064 `drop(probe)` releases the address before bind. Keep the entry point covered with a confirmed bound address or bounded bind retries. |
| `tests/e2e_tls_and_fleet_tool.rs:250` | `e2e_tls_serve_worker_and_fleet_end_to_end` | c | strengthen | F065 `free_ephemeral_addr()` drops its listener at line 168 before the daemon binds. Use an OS-assigned address reported by this daemon or retry bind collisions. |
| `tests/e2e_tls_and_fleet_tool.rs:387` | `e2e_fleet_mcp_tool_and_subagent_worker_dispatch` | c | strengthen | F066 `free_ephemeral_addr()` at line 392 leaves the same rebind window. Confirm the child owns the reported listener before dispatch. |
| `src/agent_help.rs:387`<br>`src/agent_help.rs:829` | `matches_agent_help_invocations`<br>`ignores_non_agent_help_invocations` | b | merge | F067 Repeated `is_agent_help_request(&s(...))` checks differ by argv and expected boolean. Use one labeled table. |
| `src/docs_cli.rs:932`<br>`src/docs_cli.rs:994` | `secrets_are_reported_by_line_only`<br>`bot_token_in_doc_is_reported_by_line_only` | b | keep | F068 Both check `line 4: secret` and absence of plaintext. Different credential formats require both fixtures. |
| `tests/s5_workspace_proxy.rs:541` | `main_agent_reaches_worker_workspaces_only_through_the_proxies` | a | strengthen | F102 `("direct_worker", &direct)` compares the direct sentinel count with itself at lines 709–710. Retain direct content checks and compare only other routes to that baseline. |
| `tests/e2e_tunnels.rs:207` | `fleet_forward_relays_enforces_allowlist_and_admin_can_close` | c | strengthen | F103 `forward(1)` plus `unwrap_or(0)` can confuse an unreachable upstream with access denial. Use a listening disallowed target and check the rejection record. |
| `tests/e2e_fleet_files.rs:269` | `fleet_files_ls_pull_roundtrip_force_and_escape` | c | strengthen | F104 `!esc.ok` on ../x and any audit error accept a missing file. Provide a controlled outside file and assert a confinement denial. |
| `tests/admin_http_e2e.rs:1667` | `bulk_exec_grouping_rbac_sse_history_and_rerun` | c | strengthen | F105 `first_seq_id.as_deref().unwrap_or("1")` can replay from an invented cursor. Require an actual event ID and correlate replay. |
| `tests/admin_http_e2e.rs:4660` | `g13_activation_with_pending_approval_saves_identity_without_reconsuming_token` | c | strengthen | F106 `uses_count` is checked before retries only. Re-read it after denial and approval to detect double consumption. |
| `tests/admin_http_e2e.rs:4942` | `accounts_strategy_rbac_and_audit` | c | strengthen | F107 `["cache_robin", "sticky_robin"]` leaves the expected value set before the alias. Change the starting strategy to expose a no-op. |
| `tests/rmm_http_e2e.rs:47` | `rmm_routes_and_group_scope_are_enforced` | c | strengthen | F108 The repeated jobs POST checks only `200`. Assert identical IDs and exactly one job for the idempotency key. |
| `tests/e2e_provision.rs:540` | `main_agent_provision_is_secret_blind_end_to_end` | c | strengthen | F109 `cards >= 1` can refer to the earlier card. Observe a post-claim and post-bind event before completing the leak scan. |
| `tests/e2e_acp_and_remote.rs:453` | `e2e_remote_server_executes_tools_on_client_and_enforces_auth` | c | strengthen | F110 `bad_conn.is_err()` accepts a transport failure. Verify a server authentication rejection with a working connection control. |
| `tests/e2e_tls_and_fleet_tool.rs:516` | `e2e_settings_cli_and_compact_model_persistence` | c | strengthen | F111 `show_stdout.contains("low")` can match another field. Verify the compact_reasoning value specifically. |
| `tests/token_auth_e2e.rs:324` | `freeze_unfreeze_revoke_kicks_within_1s_and_never_reopens_open_mode` | c | strengthen | F112 `from_millis(30)` assumes connection registration. Observe the exact registry entries before freezing and revoking, retaining the kick deadline. |
| `src/account_cli.rs:951` | `cli_cmd_with_requires_private_codex_subdir_for_chatgpt` | c | strengthen | F126 `contains("codex")` can accept a later executable lookup error. Require the private-directory failure before launch. |
| `src/account_cli.rs:804` | `cli_cmd_with_validates_account_home_and_bwrap_presence` | c | strengthen | F127 An empty search path via `OsStr::new("")` can still search the current directory. Use an isolated empty directory. |
| `src/account_cli.rs:887` | `run_inherited_command_reports_missing_binary_and_exit_status` | c | rewrite | F128 `if Path::new("/bin/sh").is_file()` silently skips exit checks. Run a controlled child with a known status. |
| `tests/admin_http_e2e.rs:2779` | `lists_and_downloads_archived_recording_with_admin_bearer` | c | strengthen | F129 `invalid.status` accepts 400 or 404 for unseeded paths. Seed an outside sentinel and require traversal refusal with no leaked bytes. |
| `tests/admin_http_e2e.rs:403` | `refuses_non_loopback_bind_without_tls_or_insecure` | c | strengthen | F130 `run_admin_server(cfg, core).await.unwrap_err()` on a fixed port may hang after a guard regression. Use a bounded check of the policy reason. |
| `tests/admin_http_e2e.rs:4792` | `task_lease_grant_and_revoke_are_signed_admin_only_and_audited` | c | strengthen | F131 `anon.status == 401` and root success leave authenticated non-admin access untested. Check denial for both operations. |
| `tests/e2e_orchestrator.rs:780` | `download_file_errors_never_leak_the_bot_token` | c | strengthen | F132 `drop(closed)` releases the error target to other listeners. Keep a controlled socket that closes on accept and retain redaction checks. |
| `tests/e2e_orchestrator.rs:885` | `unauthorized_media_is_dropped_before_any_get_file` | c | strengthen | F133 A `200` ms sleep can miss late work. Synchronize with dispatch completion before asserting no getFile call. |
| `tests/e2e_fleet.rs:922` | `e2e_fleet_max_acp_capacity_and_sigterm_goodbye` | c | rewrite | F134 `MOCK_SLEEP_MS=2500` races second-process startup and its queue window. Hold the first prompt until the capacity assertion completes. |

## Proposed slices

Each slice is one change with at most three test files. Slices are ordered by value and risk. Every slice runs the base gates from AGENTS.md, namely `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo check -p worker --no-default-features` and `cargo check -p worker-lite`. The last column adds the crate test gate and any extra gate. Slices that touch `crates/client/nvim/tests/run.lua` also run the headless Lua suite. Findings with a keep verdict need no change and have no slice. No test change is proposed outside this list.

| slice | crate | title | findings | files | gates |
|---|---|---|---|---|---|
| 01 | `worker` | Worker approval timeouts | F001, F007, F034 | `crates/worker/src/fleet/worker/tests.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 02 | `worker` | Worker policy and signatures | F002, F003, F006 | `crates/worker/src/fleet/worker/tests.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 03 | `worker` | Worker scope and leases | F005, F008, F009, F010 | `crates/worker/src/fleet/worker/tests.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 04 | `worker` | Worker refusals across features | F004, F011 | `crates/worker/src/fleet/worker/tests.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 05 | `server` | Telegram approval delivery | F012, F013, F014 | `crates/server/src/telegram/tests.rs` | `cargo test -p server --quiet` |
| 06 | `server` | Admin approval and cancellation readiness | F173, F174, F175 | `crates/server/src/admin/agent/audit_tests.rs`<br>`crates/server/src/admin/bulk.rs` | `cargo test -p server --quiet` |
| 07 | `harness-agent` | ACP permission decisions | F015, F138, F139 | `crates/harness-agent/src/acp/callbacks.rs`<br>`crates/harness-agent/src/acp/permission_class.rs` | `cargo test -p harness-agent --quiet` |
| 08 | `server` | Server schema parity | F016 | `crates/server/src/ops/tests.rs` | `cargo test -p server --quiet` |
| 09 | `server` | Server dispatch authority | F148, F149, F154, F164 | `crates/server/src/fleet/server/tests.rs` | `cargo test -p server --quiet` |
| 10 | `server` | Token issuance and file permissions | F155, F161, F162, F163 | `crates/server/src/fleet/tokens/tests.rs` | `cargo test -p server --quiet` |
| 11 | `harness-core` | Sandbox command assembly | F069, F070, F073, F022 | `crates/harness-core/src/tools/shell.rs` | `cargo test -p harness-core --quiet` |
| 12 | `harness-core` | Live sandbox masks | F071, F072 | `crates/harness-core/src/tools/shell.rs` | `cargo test -p harness-core --quiet` |
| 13 | `harness-core` | Workspace guard paths | F086, F087, F088, F089 | `crates/harness-core/src/tools/mod.rs` | `cargo test -p harness-core --quiet` |
| 14 | `harness-core` | Secret discovery and permissions | F090, F091 | `crates/harness-core/src/tools/secrets.rs`<br>`crates/harness-core/src/tools/workspace/tests.rs` | `cargo test -p harness-core --quiet` |
| 15 | `harness-core` | Container masks | F082, F083, F084, F085 | `crates/harness-core/src/tools/container.rs` | `cargo test -p harness-core --quiet` |
| 16 | `harness-core` | Browser grants and cleanup | F079, F080, F081 | `crates/harness-core/src/tools/browser.rs` | `cargo test -p harness-core --quiet` |
| 17 | `harness-core` | Egress and DNS isolation | F095, F096, F124 | `crates/harness-core/src/tools/web/egress_proxy.rs`<br>`crates/harness-core/src/tools/web/ssrf.rs` | `cargo test -p harness-core --quiet` |
| 18 | `harness-core` | Web responses and transport selection | F097, F121, F122, F123 | `crates/harness-core/src/tools/web/fetch.rs`<br>`crates/harness-core/src/tools/web/search.rs` | `cargo test -p harness-core --quiet` |
| 19 | `harness-agent` | Agent network policy and inputs | F169, F170, F171 | `crates/harness-agent/src/tools/scope.rs`<br>`crates/harness-agent/src/tools/web.rs`<br>`crates/harness-agent/src/tools/inbox.rs` | `cargo test -p harness-agent --quiet` |
| 20 | `harness-agent` | Account refresh and launch isolation | F039, F040, F045, F046 | `crates/harness-agent/src/accounts/tests.rs`<br>`crates/harness-agent/src/accounts/chatgpt.rs` | `cargo test -p harness-agent --quiet` |
| 21 | `harness-agent` | Quota selection and display | F041, F042, F043, F044 | `crates/harness-agent/src/accounts/tests.rs` | `cargo test -p harness-agent --quiet` |
| 22 | `harness-agent` | Storage and sandbox guards | F047, F048 | `crates/harness-agent/src/agy_store/gc.rs`<br>`crates/harness-agent/src/backends/codex/sandbox.rs` | `cargo test -p harness-agent --quiet` |
| 23 | `server` | Server webhook and package validation | F166, F167, F168 | `crates/server/src/fleet/webhooks.rs`<br>`crates/server/src/fleet/scheduler.rs` | `cargo test -p server --quiet` |
| 24 | `server` | Project skill isolation and updates | F156, F024, F165 | `crates/server/tests/skills_telegram_schedule_e2e.rs`<br>`crates/server/src/update/tests.rs` | `cargo test -p server --quiet` |
| 25 | `mini_harness` | Root authorization and pairing | F106, F129, F130, F131 | `tests/admin_http_e2e.rs` | `cargo test -p mini_harness --quiet` |
| 26 | `mini_harness` | Proxy and file confinement | F102, F103, F104 | `tests/s5_workspace_proxy.rs`<br>`tests/e2e_tunnels.rs`<br>`tests/e2e_fleet_files.rs` | `cargo test -p mini_harness --quiet` |
| 27 | `mini_harness` | Provisioning and media privacy | F109, F132, F133 | `tests/e2e_provision.rs`<br>`tests/e2e_orchestrator.rs` | `cargo test -p mini_harness --quiet` |
| 28 | `worker` | Worker PTY isolation | F032, F038 | `crates/worker/src/fleet/pty.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 29 | `worker` | Worker failover and replay | F035, F036 | `crates/worker/src/fleet/worker/tests.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 30 | `server` | Server worker registration | F023, F150, F151, F152 | `crates/server/src/fleet/server/tests.rs` | `cargo test -p server --quiet` |
| 31 | `server` | Approval and scope deadlines | F153, F157, F158 | `crates/server/src/fleet/server/tests.rs` | `cargo test -p server --quiet` |
| 32 | `server` | Knowledge worker readiness | F159, F160 | `crates/server/src/fleet/server/tests.rs` | `cargo test -p server --quiet` |
| 33 | `mini_harness` | Root listeners and authentication | F064, F065, F066, F110, F112 | `tests/token_auth_e2e.rs`<br>`tests/e2e_tls_and_fleet_tool.rs`<br>`tests/e2e_acp_and_remote.rs` | `cargo test -p mini_harness --quiet` |
| 34 | `mini_harness` | Root job and event checks | F105, F107, F108, F134 | `tests/admin_http_e2e.rs`<br>`tests/rmm_http_e2e.rs`<br>`tests/e2e_fleet.rs` | `cargo test -p mini_harness --quiet` |
| 35 | `harness-core` | Shell streaming and termination | F074, F075, F076, F077, F078 | `crates/harness-core/src/tools/shell.rs`<br>`crates/harness-core/src/tools/shell_chain.rs` | `cargo test -p harness-core --quiet` |
| 36 | `harness-agent` | Pool eviction and reuse | F098, F099, F100 | `crates/harness-agent/src/tools/subagent_pool.rs` | `cargo test -p harness-agent --quiet` |
| 37 | `harness-agent` | ACP session accounting | F142, F143, F144, F145 | `crates/harness-agent/src/acp/pool_tests.rs` | `cargo test -p harness-agent --quiet` |
| 38 | `harness-agent` | Subagent admission and shutdown | F020, F021, F125 | `crates/harness-agent/src/tools/subagent_broker/tests.rs`<br>`crates/harness-agent/src/tools/subagent/tests.rs` | `cargo test -p harness-agent --quiet` |
| 39 | `mini_harness` | Account CLI isolation | F126, F127, F128 | `src/account_cli.rs` | `cargo test -p mini_harness --quiet` |
| 40 | `harness-agent` | Role migration and settings | F049, F050, F051, F052, F053 | `crates/harness-agent/src/settings/role_candidates.rs`<br>`crates/harness-agent/src/settings.rs`<br>`crates/harness-agent/src/settings/schema.rs` | `cargo test -p harness-agent --quiet` |
| 41 | `harness-core` | Workspace schema and output limits | F117, F118, F119, F120 | `crates/harness-core/src/tools/workspace/tests.rs`<br>`crates/harness-core/tests/tool_output_limits.rs` | `cargo test -p harness-core --quiet` |
| 42 | `harness-core` | File tool fixtures | F092, F093, F094 | `crates/harness-core/src/tools/edit.rs`<br>`crates/harness-core/src/tools/ls.rs`<br>`crates/harness-core/src/tools/search.rs` | `cargo test -p harness-core --quiet` |
| 43 | `worker` | Worker install dry runs | F028, F029, F030 | `crates/worker/src/install.rs`<br>`crates/worker/src/platform/linux.rs`<br>`crates/worker/src/platform/macos.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 44 | `worker` | Worker artifact selection | F031 | `crates/worker/src/update.rs` | `cargo test -p worker --quiet` and `cargo test -p worker --no-default-features --quiet` |
| 45 | `client` | Neovim runtime, trimming and previews | F025, F136, F137 | `crates/client/src/nvim_launcher.rs`<br>`crates/client/nvim/tests/run.lua` | `cargo test -p client --quiet` and headless Lua suite `crates/client/nvim/tests/run.lua` |
| 46 | `repl-core` | REPL rejection events | F026, F027 | `crates/repl-core/src/core.rs` | `cargo test -p repl-core --quiet` |
| 47 | `server` | Markdown scaling | F057, F058, F059 | `crates/server/src/telegram/render.rs`<br>`crates/server/src/telegram/render/markdown/tests_block.rs`<br>`crates/server/src/telegram/render/markdown/tests_inline.rs` | `cargo test -p server --quiet` |
| 48 | `mini_harness` | Root server startup and CLI settings | F063, F111 | `tests/e2e_acp_and_remote.rs`<br>`tests/e2e_tls_and_fleet_tool.rs` | `cargo test -p mini_harness --quiet` |
| 49 | `server` | Autofix prompt output | F172 | `crates/server/src/bugs/autofix.rs` | `cargo test -p server --quiet` |
| 50 | `mini_harness` | CLI parsing and help | F061, F062, F067 | `src/main.rs`<br>`src/sessions_cli.rs`<br>`src/agent_help.rs` | `cargo test -p mini_harness --quiet` |
| 51 | `harness-agent` | Provider aliases and model capabilities | F056, F147 | `crates/harness-agent/src/backends/codex.rs`<br>`crates/harness-agent/src/backends/catalog.rs`<br>`crates/harness-agent/src/capabilities.rs` | `cargo test -p harness-agent --quiet` |
| 52 | `harness-agent` | Account weight tables | F054, F055 | `crates/harness-agent/src/accounts/weight.rs`<br>`crates/harness-agent/src/accounts/tests.rs` | `cargo test -p harness-agent --quiet` |
| 53 | `harness-core` | Worktree and proxy fixtures | F033, F135 | `crates/harness-core/src/proxy_proto.rs`<br>`crates/harness-core/src/tools/shell.rs` | `cargo test -p harness-core --quiet` |
