//! Test helper that records the tracing events one module logs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tracing::{
    field::{Field, Visit},
    Event, Subscriber,
};
use tracing_subscriber::{layer::Context, prelude::*, Layer};

type Captured = Arc<Mutex<Vec<(tracing::Level, BTreeMap<String, String>)>>>;

/// Records each event logged with `target` as (level, fields) while `body`
/// runs on the current thread. The `message` field holds the event's text.
pub(crate) fn capture(
    target: &'static str,
    body: impl FnOnce(),
) -> Vec<(tracing::Level, BTreeMap<String, String>)> {
    let (captured, guard) = start_capture(target);
    body();
    drop(guard);
    let events = captured.lock().unwrap().clone();
    events
}

/// Capture events until the guard drops. Async tests must use a current-thread runtime.
pub(crate) fn start_capture(target: &'static str) -> (Captured, tracing::subscriber::DefaultGuard) {
    struct Capture(Captured, &'static str);
    struct Fields(BTreeMap<String, String>);
    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.to_owned());
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), format!("{value:?}"));
        }
    }
    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() == self.1 {
                let mut fields = Fields(BTreeMap::new());
                event.record(&mut fields);
                self.0
                    .lock()
                    .unwrap()
                    .push((*event.metadata().level(), fields.0));
            }
        }
    }
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(Capture(captured.clone(), target));
    let guard = tracing::subscriber::set_default(subscriber);
    (captured, guard)
}
