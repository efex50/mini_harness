# [ANOMALY] `account usage` agy routing table shows Claude/GPT quota windows, while agy agents run Gemini models

- **Type:** anomaly
- **Found:** 2026-12-12 (live, efeserver)

## Observed

```
murat-agy (agy)
  Gemini 5h   93% left    Gemini 7d   38% left
  Claude/GPT 5h 100% left Claude/GPT 7d 76% left
...
Routing weights (cache_robin, agy):
  murat-agy       100  100%   76%  ... weight 0.760
  efe-gemini      200  100%  100%  ... exhausted
```

The routing table prints `5h/7d` from the **Claude/GPT** bucket group, because the report calls `fresh_quota_windows_for_model(store, now, model_hint)` (`crates/harness-agent/src/accounts/weight.rs` ~line 311) with no model hint. `chosen_window_buckets` (`crates/harness-agent/src/accounts/usage.rs` ~line 596) then defaults to `"claude/gpt"` for agy. But agy role agents (`fast`/`coder`/`designer`) run `gemini-4-*` models, and real routing passes the model hint, so it uses the **Gemini** windows.

Result: the operator sees `efe-gemini 100% / 100%` next to `exhausted` (its Gemini 7d is 0%). They also see weights that differ from the ones the router actually applies, and cannot judge why a subagent landed on a given account.

## Affected

- `crates/harness-agent/src/accounts/weight.rs` (routing weights report)
- `crates/harness-agent/src/accounts/usage.rs` (`chosen_window_buckets` default group)
- `src/account_cli.rs` (`account usage` output)

## Acceptance criteria

- For agy, the routing table is printed per model group (`gemini` and `claude/gpt`), or for the models the configured roles resolve to. Each row's 5h/7d/weight/exhausted values must be the ones the router would use for that group.
- `exhausted` and the displayed percentages are never contradictory within a row.
- Test covering an agy account with Gemini exhausted and Claude/GPT full.
