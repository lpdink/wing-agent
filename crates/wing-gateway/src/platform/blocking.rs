use std::{
    io,
    sync::{Arc, Mutex},
    thread,
};

use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

#[derive(Clone, Default)]
pub(crate) struct Jobs(pub(crate) TaskTracker);

struct Pending<T>(Arc<Mutex<Option<T>>>);

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        let job = self.0.lock().unwrap().take();
        drop(job);
    }
}

pub(crate) fn spawn<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = io::Result<T>> {
    start(lifetime, job, || {})
}

fn start<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
    before_start: impl FnOnce() + Send + 'static,
) -> impl Future<Output = io::Result<T>> {
    let pending = Pending(Arc::new(Mutex::new(Some((lifetime, job)))));
    let worker = pending.0.clone();
    let (send, receive) = oneshot::channel();
    // Dispatch each job directly. There is no shared queue between independent requests.
    let dispatched = thread::Builder::new()
        .name("gateway wire".into())
        .spawn(move || {
            before_start();
            let job = worker.lock().unwrap().take();
            if let Some((_lifetime, job)) = job {
                let _ = send.send(job());
            }
        });
    async move {
        // Cancellation may reclaim inputs before the native worker takes ownership.
        let _pending = pending;
        drop(dispatched?);
        receive.await.map_err(io::Error::other)
    }
}

#[cfg(test)]
pub(crate) fn spawn_paused<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
    before_start: Option<Box<dyn FnOnce() + Send>>,
) -> impl Future<Output = io::Result<T>> {
    start(lifetime, job, move || {
        if let Some(before_start) = before_start {
            before_start();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_worker_panic_reaches_the_waiter_as_an_error() {
        let result: io::Result<()> = spawn((), || panic!("wire fixture worker panic")).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
        assert_eq!(spawn((), || 42).await.unwrap(), 42);
    }

    #[tokio::test]
    async fn cancelled_running_work_keeps_its_lifetime_through_result_disposal() {
        struct Output {
            entered: Option<oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl Drop for Output {
            fn drop(&mut self) {
                let _ = self.entered.take().unwrap().send(());
                let _ = self.release.recv();
            }
        }

        let jobs = TaskTracker::new();
        let (running, started) = oneshot::channel();
        let (finish, executing) = std::sync::mpsc::channel();
        let (dropping, dropped) = oneshot::channel();
        let (dispose, disposing) = std::sync::mpsc::channel();
        let work = spawn(jobs.token(), move || {
            running.send(()).unwrap();
            executing.recv().unwrap();
            Output {
                entered: Some(dropping),
                release: disposing,
            }
        });
        started.await.unwrap();
        drop(work);
        jobs.close();
        finish.send(()).unwrap();
        dropped.await.unwrap();
        assert_eq!(jobs.len(), 1);
        dispose.send(()).unwrap();
        jobs.wait().await;
    }

    #[tokio::test]
    async fn dropping_work_before_native_start_reclaims_inputs() {
        struct Input(Option<oneshot::Sender<()>>);
        impl Drop for Input {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }

        let (entered, running) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (dropped, mut reclaimed) = oneshot::channel();
        let input = Input(Some(dropped));
        let work = start(
            (),
            move || {
                drop(input);
                panic!("cancelled job started");
            },
            move || {
                entered.send(()).unwrap();
                let _ = blocked.recv();
            },
        );
        running.await.unwrap();
        drop(work);
        assert_eq!(reclaimed.try_recv(), Ok(()));
        release.send(()).unwrap();
    }
}
