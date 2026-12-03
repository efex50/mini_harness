//! Process panic hook that records the panic and its backtrace.

use std::backtrace::Backtrace;
use std::collections::BTreeMap;

use crate::layer::{in_layer, now_ms, sanitize};
use crate::record::{LogLevel, LogRecord};
use crate::store::LogStore;

/// Wraps the current panic hook: runs `pre` (e.g. restore the terminal), records an `mh::panic`
/// error in `store`, then calls the previous hook.
///
/// The record goes straight into `store`, so neither the capture filter nor a scoped subscriber
/// can hide it. Panics contained inside the log layer only reach the previous hook.
pub fn install_panic_hook(store: LogStore, pre: impl Fn() + Send + Sync + 'static) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !in_layer() {
            pre();
            let payload = info.payload();
            let reason = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            let backtrace = Backtrace::force_capture();
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()));
            let message = sanitize(
                format_args!("panic: {reason}\n{backtrace}"),
                store.msg_max(),
            );
            store.push(LogRecord {
                seq: 0,
                ts_ms: now_ms(),
                level: LogLevel::Error,
                target: "mh::panic".to_string(),
                file_line: location,
                message,
                fields: BTreeMap::new(),
                scope: None,
            });
        }
        previous(info);
    }));
}
