//! Separate binary: only a global subscriber lets a re-entrant event reach the layer again
//! (`tracing` itself swallows it under a scoped one).

use std::fmt;

use harness_diag::{DiagConfig, LogQuery, init};

struct LogsWhileFormatting;

impl fmt::Debug for LogsWhileFormatting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        tracing::error!("nested");
        f.write_str("outer-value")
    }
}

#[test]
fn reentrant_events_are_dropped_and_counted() {
    let diag = init(DiagConfig::default()).unwrap();
    tracing::info!(value = ?LogsWhileFormatting, "outer");
    tracing::info!("after");

    let messages: Vec<String> = diag
        .store
        .query(&LogQuery::default())
        .iter()
        .map(|r| r.message.clone())
        .collect();
    assert_eq!(messages, ["outer", "after"]);
    assert_eq!(diag.store.stats().dropped_reentrant, 1);
}
