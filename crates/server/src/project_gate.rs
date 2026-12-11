//! One running turn per project, with a small FIFO queue behind it.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_core::sync::lock_or_recover;
use tokio::sync::oneshot;

const MAX_WAITERS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateHolder {
    Telegram {
        chat_id: i64,
        thread_id: Option<i64>,
    },
    MainHandoff {
        turn_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateBusy {
    AlreadyRunningSameChat,
    QueueFull,
    TimedOut,
}

struct Waiter {
    ticket: u64,
    who: GateHolder,
    grant: oneshot::Sender<()>,
}

struct Slot {
    ticket: u64,
    holder: GateHolder,
    queue: VecDeque<Waiter>,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    /// A project has an entry exactly while its gate is held.
    slots: HashMap<String, Slot>,
}

type Shared = Arc<Mutex<State>>;

#[derive(Default)]
pub struct ProjectGate {
    state: Shared,
}

/// A place at the gate; dropping it releases the gate or leaves the queue.
pub struct GateGuard {
    state: Shared,
    project_id: String,
    ticket: u64,
}

impl std::fmt::Debug for GateGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateGuard")
            .field("project_id", &self.project_id)
            .field("ticket", &self.ticket)
            .finish()
    }
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        let mut state = lock_or_recover(&self.state, "project_gate");
        let Some(slot) = state.slots.get_mut(&self.project_id) else {
            return;
        };
        if slot.ticket != self.ticket {
            slot.queue.retain(|w| w.ticket != self.ticket);
            return;
        }
        match slot.queue.pop_front() {
            // The holder changes under the same lock, so there is no unowned window. If the
            // receiver is already gone, that waiter's own guard releases the gate next.
            Some(next) => {
                slot.ticket = next.ticket;
                slot.holder = next.who;
                let _ = next.grant.send(());
            }
            None => {
                state.slots.remove(&self.project_id);
            }
        }
    }
}

impl ProjectGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn holder(&self, project_id: &str) -> Option<GateHolder> {
        lock_or_recover(&self.state, "project_gate")
            .slots
            .get(project_id)
            .map(|slot| slot.holder.clone())
    }

    /// Takes the gate, or queues a waiter and returns its grant channel.
    fn enter(
        &self,
        project_id: &str,
        who: GateHolder,
    ) -> Result<(GateGuard, Option<oneshot::Receiver<()>>), GateBusy> {
        let mut state = lock_or_recover(&self.state, "project_gate");
        let ticket = state.next_ticket;
        state.next_ticket = ticket.wrapping_add(1);
        let granted = match state.slots.get_mut(project_id) {
            Some(slot) => {
                if matches!(who, GateHolder::Telegram { .. }) && slot.holder == who {
                    return Err(GateBusy::AlreadyRunningSameChat);
                }
                if slot.queue.len() >= MAX_WAITERS {
                    return Err(GateBusy::QueueFull);
                }
                let (grant, granted) = oneshot::channel();
                slot.queue.push_back(Waiter { ticket, who, grant });
                Some(granted)
            }
            None => {
                state.slots.insert(
                    project_id.to_string(),
                    Slot {
                        ticket,
                        holder: who,
                        queue: VecDeque::new(),
                    },
                );
                None
            }
        };
        let guard = GateGuard {
            state: Arc::clone(&self.state),
            project_id: project_id.to_string(),
            ticket,
        };
        Ok((guard, granted))
    }

    /// Waits up to `wait` for the gate. Cancelling the future gives up the queue place.
    pub async fn acquire(
        &self,
        project_id: &str,
        who: GateHolder,
        wait: Duration,
    ) -> Result<GateGuard, GateBusy> {
        let (guard, granted) = self.enter(project_id, who)?;
        let Some(granted) = granted else {
            return Ok(guard);
        };
        match tokio::time::timeout(wait, granted).await {
            Ok(Ok(())) => Ok(guard),
            // Dropping `guard` leaves the queue (or releases a grant that raced the timeout).
            _ => Err(GateBusy::TimedOut),
        }
    }

    #[cfg(test)]
    fn waiting(&self, project_id: &str) -> usize {
        lock_or_recover(&self.state, "project_gate")
            .slots
            .get(project_id)
            .map_or(0, |slot| slot.queue.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    fn chat(chat_id: i64) -> GateHolder {
        GateHolder::Telegram {
            chat_id,
            thread_id: None,
        }
    }

    fn queue(
        gate: &Arc<ProjectGate>,
        chat_id: i64,
    ) -> tokio::task::JoinHandle<Result<GateGuard, GateBusy>> {
        let gate = Arc::clone(gate);
        tokio::spawn(async move { gate.acquire("p", chat(chat_id), LONG).await })
    }

    async fn until_waiting(gate: &ProjectGate, n: usize) {
        while gate.waiting("p") != n {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn mutual_exclusion_and_release_on_drop() {
        let gate = Arc::new(ProjectGate::new());
        let first = gate.acquire("p", chat(1), LONG).await.unwrap();
        let _other = gate.acquire("q", chat(1), LONG).await.unwrap();
        let second = queue(&gate, 2);
        until_waiting(&gate, 1).await;
        assert!(!second.is_finished());
        assert_eq!(gate.holder("p"), Some(chat(1)));

        drop(first);
        assert_eq!(gate.holder("p"), Some(chat(2)));
        let second = second.await.unwrap().unwrap();
        drop(second);
        assert_eq!(gate.holder("p"), None);
    }

    #[tokio::test]
    async fn fifth_waiter_is_rejected() {
        let gate = Arc::new(ProjectGate::new());
        let _held = gate.acquire("p", chat(0), LONG).await.unwrap();
        let waiters: Vec<_> = (1..=4).map(|id| queue(&gate, id)).collect();
        until_waiting(&gate, 4).await;
        assert_eq!(
            gate.acquire("p", chat(5), LONG).await.unwrap_err(),
            GateBusy::QueueFull
        );
        for waiter in waiters {
            waiter.abort();
            let _ = waiter.await;
        }
        assert_eq!(gate.waiting("p"), 0);
    }

    #[tokio::test]
    async fn same_chat_is_rejected_immediately() {
        let gate = ProjectGate::new();
        let _held = gate.acquire("p", chat(1), LONG).await.unwrap();
        assert_eq!(
            gate.acquire("p", chat(1), LONG).await.unwrap_err(),
            GateBusy::AlreadyRunningSameChat
        );
        // Another topic of the same chat is a different conversation.
        let topic = GateHolder::Telegram {
            chat_id: 1,
            thread_id: Some(2),
        };
        assert_eq!(
            gate.acquire("p", topic, Duration::ZERO).await.unwrap_err(),
            GateBusy::TimedOut
        );
    }

    #[tokio::test]
    async fn timed_out_waiter_leaves_the_queue() {
        let gate = ProjectGate::new();
        let held = gate.acquire("p", chat(1), LONG).await.unwrap();
        let handoff = GateHolder::MainHandoff {
            turn_id: "t".into(),
        };
        assert_eq!(
            gate.acquire("p", handoff, Duration::from_millis(10))
                .await
                .unwrap_err(),
            GateBusy::TimedOut
        );
        assert_eq!(gate.waiting("p"), 0);
        drop(held);
        assert_eq!(gate.holder("p"), None);
    }

    #[tokio::test]
    async fn waiter_cancelled_after_its_grant_releases_the_gate() {
        let gate = Arc::new(ProjectGate::new());
        let held = gate.acquire("p", chat(1), LONG).await.unwrap();
        let waiter = queue(&gate, 2);
        until_waiting(&gate, 1).await;
        drop(held);
        // The current-thread runtime has not polled the waiter since the grant.
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(gate.holder("p"), None);
    }
}
