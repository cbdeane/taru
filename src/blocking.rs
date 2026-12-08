//! Admission is owned by the worker, not by its async waiter.
use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;

static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(4)));

pub(crate) async fn run<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    admitted(&SLOTS, operation).await
}

async fn admitted<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let permit = Arc::clone(slots)
        .acquire_owned()
        .await
        .expect("internal semaphore never closes");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_worker_does_not_block_scheduler_or_release_admission_on_cancel() {
        let slots = Arc::new(Semaphore::new(1));
        let (entered, started) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let worker_slots = slots.clone();
        let waiter = tokio::spawn(async move {
            admitted(&worker_slots, move || {
                entered.send(()).unwrap();
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            })
            .await
            .unwrap();
        });
        started.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let mut next = Box::pin(admitted(&slots, || 42));
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(slots.available_permits(), 0);
        release.send(()).unwrap();
        assert_eq!(next.await.unwrap(), 42);
    }
}
