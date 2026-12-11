# BUG-005: Telegram approval prompts arrive delayed/batched AFTER assistant reply (35s timeouts) and fire before argument validation

- **Tracker ID:** `bug_52ff2c25848e`
- **Severity:** Critical
- **Component:** telegram / approvals / message-queue
- **Project:** `mini-harness` (`/home/efe/projeler/mini_harness`)

## Observed / Repro

1. During a single turn, Main Agent calls `fleet` with `action: "exec"` (including invalid probes missing `selector`/`command`, and then a valid `exec` command).
2. In Telegram, the user receives NO approval prompts while the tool call is actively waiting.
3. The real `fleet exec` hits `tool call timed out · 35001ms`.
4. ONLY AFTER the assistant finishes its turn and sends the final text reply do the queued/past approval messages (`apr_6`, `apr_7`, etc.) arrive in a batch in Telegram — out of order and too late!


## Evidence

```text
[22:51] Assistant final reply delivered FIRST
[22:51] apr_6: fleet {"action":"exec"} (arrived AFTER reply!)
[22:52] apr_7: fleet {"action":"exec","selector":"efeserver-efeserver-fed0ce"} (arrived AFTER reply!)
Actual fleet exec (mkdir bug/...) timed out at 35001ms (0/1 ok, 1 timeout) before user ever saw its approval prompt!
```

## Investigation & Fix Requirements

1. **Telegram outbound queue / turn-lock deadlock or buffering:** Approval messages MUST be flushed and delivered to Telegram IMMEDIATELY (independent of the active turn/reply lock or outbound batching), NEVER delayed until after the assistant reply finishes!
2. **Past messages arriving in a delayed batch:** Check Telegram polling/webhook/outbound sender loop for blocking awaits inside the turn handler that starve Telegram updates/sends while a tool call is awaiting approval.
3. **Approval triggered BEFORE argument validation:** `apr_6` (`fleet {"action":"exec"}`) and `apr_7` (`fleet {"action":"exec","selector":"..."}`) generated approval prompts even though required fields were missing and validation failed. Always validate tool arguments before creating an approval request.
4. **35s tool timeout vs human approval wait:** Waiting for human approval must not race against a short 35s worker/tool timeout (and in `/mode yolo` / autonomous mode, unnecessary approvals should not block at all).
5. Add tests (`cargo test`) verifying approval messages are sent concurrently/immediately while a turn is blocked waiting for approval, and invalid args do not emit approvals. Delete `bug/005-telegram-approvals-delayed-after-reply-and-batched.md` once fixed and verified.

## Acceptance Criteria
- Approval prompts reach Telegram immediately while the turn is blocked on approval (never after the final reply).
- Invalid tool arguments are rejected before any approval request is created.
- Human approval wait does not race the 35s tool timeout; `/mode yolo` does not block on unnecessary approvals.
- `cargo test` passes.
- **Delete this file (`bug/005-telegram-approvals-delayed-after-reply-and-batched.md`) once fixed and verified.**
