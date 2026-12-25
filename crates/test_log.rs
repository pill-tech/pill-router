//! What a test logs, line by line. Not part of any crate: tests include this
//! file with `#[path]`.

#![allow(dead_code)]

use std::sync::{Arc, Mutex, OnceLock};
use tracing::dispatcher::{DefaultGuard, Dispatch, set_default};
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};

/// What the panics of [`TestLog::panicking_at`] say, as if they quoted a
/// provider's reply.
pub const PANIC_TEXT: &str = "cannot read reply {token: hunter2}";

/// Keeps what this thread logs, until dropped.
pub struct TestLog {
    lines: Arc<Mutex<Vec<String>>>,
    _listening: DefaultGuard,
}

impl TestLog {
    pub fn listen() -> Self {
        Self::start(None)
    }

    /// Panics with [`PANIC_TEXT`] in whoever logs a line with `text` in it,
    /// each time.
    pub fn panicking_at(text: &'static str) -> Self {
        Self::start(Some(text))
    }

    fn start(panics_at: Option<&'static str>) -> Self {
        // With one subscriber alone, a line that another test's thread logs
        // first is taken for one nobody listens to. So there are always two.
        static SECOND: OnceLock<Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| Dispatch::new(Lines::default()));
        let lines = Lines {
            panics_at,
            ..Lines::default()
        };
        Self {
            lines: lines.lines.clone(),
            _listening: set_default(&Dispatch::new(lines)),
        }
    }

    /// The lines so far that hold `text`.
    pub fn lines(&self, text: &str) -> Vec<String> {
        let lines = self.lines.lock().unwrap();
        lines.iter().filter(|l| l.contains(text)).cloned().collect()
    }
}

#[derive(Default)]
struct Lines {
    lines: Arc<Mutex<Vec<String>>>,
    panics_at: Option<&'static str>,
}

impl Subscriber for Lines {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        struct Text(String);
        impl Visit for Text {
            fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
                self.0 += &format!(" {}={v:?}", f.name());
            }
        }
        let mut line = Text(event.metadata().level().to_string());
        event.record(&mut line);
        self.lines.lock().unwrap().push(line.0.clone());
        if self.panics_at.is_some_and(|at| line.0.contains(at)) {
            panic!("{PANIC_TEXT}");
        }
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}
