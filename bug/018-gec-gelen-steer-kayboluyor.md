# 018 — A steer that arrives while a task is finishing is reported as delivered but lost

- **Found:** 2026-12-22, documentation review; from reading the code, not reproduced.
- **Severity:** low. A short window at the end of a task.

## Issue

After the last turn `execute_fleet_task_inner` (`crates/worker/src/fleet/worker/fleet_task.rs`) detaches the session, but the task's inbox stays registered until `run_fleet_task` removes it. In between, `deliver_task_steer` finds no active handler and buffers the message as if the session had not started yet. The sender sees success and nobody reads the message. Buffering is right before the first attach and between quota retries.

## Acceptance criteria

- Once no further attempt will start, a steer fails with `ERR_TASK_NOT_FOUND`, or the unread message is returned to the sender.
- A test for the window, and one showing that a steer during a quota retry still arrives.
