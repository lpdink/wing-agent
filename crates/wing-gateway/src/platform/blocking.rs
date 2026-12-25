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

#[derive(Default)]
pub(crate) struct Worker(Option<oneshot::Sender<Continuation>>);

struct Continuation(Box<dyn FnOnce() -> Option<oneshot::Receiver<Continuation>> + Send>);

pub(crate) fn spawn<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = io::Result<T>> {
    start(
        lifetime,
        job,
        None,
        None,
        #[cfg(test)]
        None,
    )
}

pub(crate) fn reuse<T: Send + 'static>(
    worker: &mut Worker,
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
    before_start: Option<Box<dyn FnOnce() + Send>>,
) -> impl Future<Output = io::Result<T>> + '_ {
    start(
        lifetime,
        job,
        before_start,
        Some(worker),
        #[cfg(test)]
        None,
    )
}

fn start<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
    before_start: Option<Box<dyn FnOnce() + Send>>,
    mut reuse: Option<&mut Worker>,
    #[cfg(test)] after_delivery: Option<Box<dyn FnOnce() + Send>>,
) -> impl Future<Output = io::Result<T>> + '_ {
    let pending = Pending(Arc::new(Mutex::new(Some((lifetime, job)))));
    let worker = pending.0.clone();
    let (send, receive) = oneshot::channel();
    let (waiter, finished) = oneshot::channel::<()>();
    let result = Arc::new(Mutex::new(None));
    let output = result.clone();
    let reusable = reuse.is_some();
    let work = move || {
        if let Some(before_start) = before_start {
            before_start();
        }
        let (_lifetime, job) = worker.lock().unwrap().take()?;
        let value = job();
        *output.lock().unwrap() = Some(value);
        let (next, idle) = reusable.then(oneshot::channel).unzip();
        let delivered = send.send(next).is_ok();
        #[cfg(test)]
        if delivered && let Some(after_delivery) = after_delivery {
            after_delivery();
        }
        if delivered {
            // The worker owns an unclaimed result even after the ready notification.
            let _ = finished.blocking_recv();
        }
        let unclaimed = output.lock().unwrap().take();
        drop(unclaimed);
        idle.filter(|_| delivered)
    };
    // The next handoff is available only after this job finishes. Losing the waiter also loses the handoff.
    let dispatched = match reuse.as_mut().and_then(|worker| worker.0.take()) {
        Some(idle) => idle
            .send(Continuation(Box::new(work)))
            .map_err(|_| io::Error::other("native wire worker stopped")),
        None => thread::Builder::new()
            .name("gateway wire".into())
            .spawn(move || {
                let mut next = work();
                while let Some(receiver) = next {
                    next = receiver.blocking_recv().ok().and_then(|job| (job.0)());
                }
            })
            .map(drop),
    };
    async move {
        // Cancellation may reclaim inputs before the native worker takes ownership.
        let _pending = pending;
        dispatched?;
        let _waiter = waiter;
        let idle = receive.await.map_err(io::Error::other)?;
        let value = result.lock().unwrap().take().unwrap();
        if let Some(worker) = reuse {
            worker.0 = idle;
        }
        Ok(value)
    }
}

#[cfg(test)]
pub(crate) fn spawn_paused<T: Send + 'static>(
    lifetime: impl Send + 'static,
    job: impl FnOnce() -> T + Send + 'static,
    before_start: Option<Box<dyn FnOnce() + Send>>,
) -> impl Future<Output = io::Result<T>> {
    start(lifetime, job, before_start, None, None)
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
    async fn unclaimed_delivered_results_are_disposed_before_shutdown() {
        struct Output(
            std::sync::mpsc::Receiver<()>,
            Option<oneshot::Sender<thread::ThreadId>>,
        );
        impl Drop for Output {
            fn drop(&mut self) {
                let _ = self.1.take().unwrap().send(thread::current().id());
                self.0.recv().unwrap();
            }
        }

        for reuse_worker in [false, true] {
            let jobs = TaskTracker::new();
            let mut worker = Worker::default();
            let native = if reuse_worker {
                Some(
                    reuse(&mut worker, (), || thread::current().id(), None)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            let (made, ready) = oneshot::channel();
            let (sent, delivered) = oneshot::channel();
            let (drop_started, dropping) = oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let pending = start(
                jobs.token(),
                move || {
                    made.send(thread::current().id()).unwrap();
                    Output(wait, Some(drop_started))
                },
                None,
                reuse_worker.then_some(&mut worker),
                Some(Box::new(move || sent.send(()).unwrap())),
            );
            let thread = ready.await.unwrap();
            assert!(native.is_none_or(|native| native == thread));
            delivered.await.unwrap();
            jobs.close();
            drop(pending);
            assert_eq!(dropping.await.unwrap(), thread);
            assert_eq!(jobs.len(), 1);
            assert!(futures_util::poll!(std::pin::pin!(jobs.wait())).is_pending());
            assert_eq!(spawn((), || 42).await.unwrap(), 42);
            release.send(()).unwrap();
            jobs.wait().await;
        }
    }

    #[tokio::test]
    async fn feed_reuse_stops_at_cancelled_handoff() {
        let mut worker = Worker::default();
        let first = reuse(&mut worker, (), || thread::current().id(), None)
            .await
            .unwrap();
        let second = reuse(&mut worker, (), || thread::current().id(), None)
            .await
            .unwrap();
        assert_eq!(first, second);

        let jobs = TaskTracker::new();
        let (entered, running) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let work = reuse(
            &mut worker,
            jobs.token(),
            || panic!("cancelled continuation started"),
            Some(Box::new(move || {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
            })),
        );
        running.await.unwrap();
        drop(work);
        assert!(jobs.is_empty());
        let replacement = reuse(&mut worker, (), || thread::current().id(), None)
            .await
            .unwrap();
        assert_ne!(first, replacement);
        release.send(()).unwrap();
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
            Some(Box::new(move || {
                entered.send(()).unwrap();
                let _ = blocked.recv();
            })),
            None,
            None,
        );
        running.await.unwrap();
        drop(work);
        assert_eq!(reclaimed.try_recv(), Ok(()));
        release.send(()).unwrap();
    }
}
