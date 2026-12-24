use std::sync::{Arc, Mutex};

use tokio::task::JoinError;
use tokio_util::task::AbortOnDropHandle;

struct Pending<T>(Arc<Mutex<Option<T>>>);

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        let job = self.0.lock().unwrap().take();
        drop(job);
    }
}

pub(crate) fn spawn<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = Result<T, JoinError>> {
    let pending = Pending(Arc::new(Mutex::new(Some(job))));
    let worker = pending.0.clone();
    let handle = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let job = worker.lock().unwrap().take()?;
        Some(job())
    }));
    async move {
        // Dropping the waiter takes the inputs of a queued job. A running job owns them.
        let _pending = pending;
        handle
            .await
            .map(|output| output.expect("a running waiter owns its blocking job"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn dropping_queued_work_releases_inputs_before_a_worker_is_free() {
        struct Input(Option<oneshot::Sender<()>>);
        impl Drop for Input {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, running) = oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            });
            running.await.unwrap();
            let (dropped, mut reclaimed) = oneshot::channel();
            let input = Input(Some(dropped));
            let work = spawn(move || {
                drop(input);
                panic!("cancelled job started");
            });
            drop(work);
            assert_eq!(reclaimed.try_recv(), Ok(()));
            release.send(()).unwrap();
            blocker.await.unwrap();
        });
    }
}
