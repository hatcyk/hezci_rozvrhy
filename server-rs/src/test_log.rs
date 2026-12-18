//! Support for tests that capture the log.
//!
//! A test captures what the code under test logs with a subscriber of its own thread
//! (`tracing::subscriber::set_default`). tracing remembers for every callsite whether anybody
//! is interested in it, and while exactly one subscriber is registered in the process it asks
//! only the subscriber of the thread that reaches the callsite first. When that thread is a
//! test without a capture, the answer is "nobody", and the capturing test next to it loses its
//! events until some other test registers a subscriber: the first lines of a capture go
//! missing (51 of 60 on CI, about one run in a hundred on a laptop).
//!
//! With one more subscriber registered for the whole process, tracing asks every registered
//! subscriber instead, and this one answers "ask again for each event", so the subscriber of
//! the thread that logs always gets its say. It never takes an event itself.

use std::sync::Once;
use tracing::span;
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};

struct AskEveryTime;

impl Subscriber for AskEveryTime {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }
    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::TRACE)
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Call before `tracing::subscriber::set_default` in a test. Does its work once per process;
/// a process that already has a global subscriber needs nothing and keeps it.
pub fn reliable_scoped_capture() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tracing::subscriber::set_global_default(AskEveryTime);
    });
}
