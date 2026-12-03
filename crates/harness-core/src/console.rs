//! Tracks whether an interactive frontend currently owns diagnostic console output.

use std::sync::atomic::{AtomicBool, Ordering};

static OWNED: AtomicBool = AtomicBool::new(false);

/// Set while a log printer renders warnings itself, so raw stderr writes are suppressed.
pub fn set_owned(owned: bool) {
    OWNED.store(owned, Ordering::SeqCst);
}

/// Without an owner, callers should still write warnings to stderr.
pub fn owned() -> bool {
    OWNED.load(Ordering::SeqCst)
}
