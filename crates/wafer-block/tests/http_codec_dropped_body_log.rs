//! Under a status that allows no body (204, 205 or 304) the codec logs the
//! body it drops, when the block sent one. An error has none, so nothing is
//! logged for it.
//!
//! The only test of its file, so that it runs alone in its process:
//! `tracing` keeps for each call site whether anything listens there, and a
//! test on another thread, where nothing does, could settle that first.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use tracing::{span, Event, Level, Metadata, Subscriber};
use wafer_block::{
    core_types::{ErrorCode, MetaEntry, WaferError},
    http_codec::{buffered_to_http_response, error_to_http_response, HttpResponseParts},
    streams::output::BufferedResponse,
};

/// Counts the warnings it receives.
struct CountWarnings(Arc<AtomicUsize>);

impl Subscriber for CountWarnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == Level::WARN
    }
    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}
    fn event(&self, _event: &Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn enter(&self, _span: &span::Id) {}
    fn exit(&self, _span: &span::Id) {}
}

/// How many warnings `render` logs.
fn warnings(render: impl FnOnce() -> HttpResponseParts) -> usize {
    let count = Arc::new(AtomicUsize::new(0));
    tracing::subscriber::with_default(CountWarnings(count.clone()), render);
    count.load(Ordering::Relaxed)
}

#[test]
fn only_a_body_the_block_sent_is_logged_as_dropped() {
    for status in ["204", "205", "304"] {
        let meta = vec![MetaEntry {
            key: "resp.status".into(),
            value: status.into(),
        }];
        for (body, logged) in [(b"body".to_vec(), 1), (Vec::new(), 0)] {
            let bytes = body.len();
            let response = BufferedResponse {
                body,
                meta: meta.clone(),
            };
            assert_eq!(
                warnings(|| buffered_to_http_response(response)),
                logged,
                "{bytes} bytes under a {status}"
            );
        }
        let mut error = WaferError::new(ErrorCode::NotFound, "gone");
        error.meta = meta;
        assert_eq!(
            warnings(|| error_to_http_response(&error)),
            0,
            "an error under a {status}"
        );
    }
}
