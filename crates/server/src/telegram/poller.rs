//! Long-polling loop for `getUpdates` with offset persistence, 409 Conflict backoff,
//! 429 `retry_after` handling, and exponential backoff on transport/5xx errors.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::telegram::client::{TelegramClient, TelegramError};
use crate::telegram::state::UpdateStateStore;
use crate::telegram::types::Update;

const MAX_BACKOFF_SECS: u64 = 60;

/// Runs the long-polling loop until `shutdown_rx` becomes `true`.
///
/// Never automatically invokes `deleteWebhook` on HTTP 409 Conflict — only logs a redacted
/// warning and backs off exponentially up to 60s.
pub async fn run_poller(
    client: TelegramClient,
    mut state: UpdateStateStore,
    poll_timeout_secs: u64,
    tx: mpsc::Sender<Update>,
    mut shutdown_rx: watch::Receiver<bool>,
    on_conflict: Arc<dyn Fn() + Send + Sync>,
    on_poll_error: Arc<dyn Fn() + Send + Sync>,
) {
    let mut error_backoff_secs = 1u64;
    let mut conflict_backoff_secs = 2u64;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let offset = state.next_offset();
        let poll_fut = client.get_updates(offset, poll_timeout_secs);
        let result = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = poll_fut => res,
        };

        match result {
            Ok(updates) => {
                error_backoff_secs = 1;
                conflict_backoff_secs = 2;
                let mut highest_id: Option<i64> = None;
                for upd in updates {
                    let uid = upd.update_id;
                    highest_id = Some(highest_id.map_or(uid, |prev| prev.max(uid)));
                    if !state.accept_update(uid) {
                        continue;
                    }
                    if tx.send(upd).await.is_err() {
                        return;
                    }
                }
                if let Some(max_id) = highest_id
                    && let Err(err) = state.commit_update_id(max_id)
                {
                    eprintln!("[telegram] failed to persist update offset: {err:#}");
                }
            }
            Err(TelegramError::Conflict { description }) => {
                on_conflict();
                eprintln!(
                    "[telegram] poller 409 conflict (another poller or active webhook; use --telegram-reset-webhook if intended): {description}"
                );
                let sleep_dur = next_delay(&mut conflict_backoff_secs);
                if wait_or_shutdown(&mut shutdown_rx, sleep_dur).await {
                    break;
                }
            }
            Err(TelegramError::RateLimited {
                retry_after_secs,
                description,
            }) => {
                on_poll_error();
                eprintln!(
                    "[telegram] poller 429 rate limited for {retry_after_secs}s: {description}"
                );
                if wait_or_shutdown(&mut shutdown_rx, Duration::from_secs(retry_after_secs)).await {
                    break;
                }
            }
            Err(err) => {
                on_poll_error();
                eprintln!("[telegram] poller error (retrying in {error_backoff_secs}s): {err}");
                let sleep_dur = next_delay(&mut error_backoff_secs);
                if wait_or_shutdown(&mut shutdown_rx, sleep_dur).await {
                    break;
                }
            }
        }
    }
}

fn next_delay(backoff_secs: &mut u64) -> Duration {
    let delay = Duration::from_secs(*backoff_secs);
    *backoff_secs = (*backoff_secs * 2).min(MAX_BACKOFF_SECS);
    delay
}

async fn wait_or_shutdown(shutdown_rx: &mut watch::Receiver<bool>, dur: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => *shutdown_rx.borrow(),
        res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_delay_doubles_both_backoffs_up_to_sixty_seconds() {
        for (mut backoff_secs, expected) in [
            (1, [1, 2, 4, 8, 16, 32, 60, 60]),
            (2, [2, 4, 8, 16, 32, 60, 60, 60]),
        ] {
            for secs in expected {
                assert_eq!(next_delay(&mut backoff_secs), Duration::from_secs(secs));
            }
        }
    }
}
