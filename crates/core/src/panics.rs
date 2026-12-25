//! Keeps a panic to the piece of work it happened in.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::task::Poll;

/// Run `run`, a piece of the background work `work` names. When it panics, log
/// that it ended and return `None`: a loop goes on, and tries again at its
/// usual time.
///
/// The panic's own text can quote a provider's reply, so it is dropped here.
pub async fn contain<T>(work: &'static str, run: impl Future<Output = T>) -> Option<T> {
    let mut run = pin!(run);
    std::future::poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| run.as_mut().poll(cx))) {
            Ok(polled) => polled.map(Some),
            Err(_) => {
                tracing::error!("{work} ended unexpectedly");
                Poll::Ready(None)
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_ends_only_the_work_it_happened_in() {
        assert_eq!(contain("a test", async { 7 }).await, Some(7));
        let later = async {
            tokio::task::yield_now().await;
            7
        };
        assert_eq!(contain("a test", later).await, Some(7));
        let lock = tokio::sync::Mutex::new(());
        let panics = async {
            let _held = lock.lock().await;
            tokio::task::yield_now().await;
            panic!("not at its first step");
        };
        assert_eq!(contain::<()>("a test", panics).await, None);
        assert!(lock.try_lock().is_ok(), "what it held is free again");
    }
}
