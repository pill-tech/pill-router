//! What a panic prints to stderr, which is the service's log.
//!
//! As Rust's own hook does: the thread, the place in the code, and a backtrace
//! when `RUST_BACKTRACE` asks for one. But the panic's text only when it is
//! compiled in: one put together at run time can quote a provider's reply, a
//! token included.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::Write;
use std::panic::PanicHookInfo;

/// Printed for a text put together at run time.
const LEFT_OUT: &str = "(text left out: it may quote private data)";

/// Print every panic of this process this way from now on.
pub fn install() {
    std::panic::set_hook(Box::new(report));
}

/// Never panics itself, which would end the process: what cannot be written is
/// dropped.
fn report(info: &PanicHookInfo<'_>) {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let place = match info.location() {
        Some(at) => at.to_string(),
        None => "an unknown place".to_string(),
    };
    let text = info.payload().downcast_ref::<&'static str>();
    let text = text.copied().unwrap_or(LEFT_OUT);
    let head = format!("\nthread '{name}' panicked at {place}:\n{text}\n");
    let _ = std::io::stderr().write_all(head.as_bytes());

    let trace = Backtrace::capture();
    let trace = if trace.status() == BacktraceStatus::Captured {
        format!("stack backtrace:\n{trace}\n")
    } else {
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n".into()
    };
    let _ = std::io::stderr().write_all(trace.as_bytes());
}
