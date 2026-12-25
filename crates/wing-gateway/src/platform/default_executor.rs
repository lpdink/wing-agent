//! Scheduling for operations submitted to the Python event loop's default executor.

use std::sync::{Arc, LazyLock, Mutex, Weak};

use tokio::{
    runtime::{Handle, Id},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};
use tracing::Instrument;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, Shutdown};

type LoopExecutors = Vec<(Id, Weak<Executor>)>;
static LOOPS: LazyLock<Mutex<LoopExecutors>> = LazyLock::new(Mutex::default);

pub(crate) struct Executor {
    slots: Arc<Semaphore>,
    jobs: TaskTracker,
    closed: Mutex<bool>,
}

pub(crate) fn current() -> Arc<Executor> {
    let id = Handle::current().id();
    let mut loops = LOOPS.lock().unwrap();
    loops.retain(|(_, pool)| pool.strong_count() != 0);
    if let Some(pool) = loops
        .iter()
        .find_map(|(key, pool)| (*key == id).then(|| pool.upgrade()).flatten())
    {
        return pool;
    }
    let pool = Arc::new(Executor {
        slots: Arc::new(Semaphore::new(workers())),
        jobs: TaskTracker::new(),
        closed: Mutex::new(false),
    });
    loops.push((id, Arc::downgrade(&pool)));
    pool
}

pub(crate) fn workers() -> usize {
    #[cfg(unix)]
    let cpus = {
        // CPython 3.12 os.cpu_count() uses online CPUs, independently of process affinity.
        let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        usize::try_from(online)
            .ok()
            .filter(|&count| count > 0)
            .unwrap_or(1)
    };
    #[cfg(not(unix))]
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    cpus.saturating_add(4).min(32)
}

pub(crate) struct Lease {
    _slot: OwnedSemaphorePermit,
    _tracked: TaskTrackerToken,
    _pool: Arc<Executor>,
}

pub(crate) async fn borrow(cancel: &CancellationToken) -> Result<Lease> {
    let pool = current();
    let slot = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancelled()),
        slot = pool.slots.clone().acquire_owned() => slot.map_err(|_| closed())?,
    };
    let tracked = {
        let closed = pool.closed.lock().unwrap();
        if *closed {
            return Err(self::closed());
        }
        pool.jobs.token()
    };
    Ok(Lease {
        _pool: pool,
        _slot: slot,
        _tracked: tracked,
    })
}

pub(crate) async fn run<T, F>(
    cancel: &CancellationToken,
    work: impl FnOnce(CancellationToken) -> F + Send + 'static,
) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let cancel = cancel.child_token();
    let _drop = cancel.clone().drop_guard();
    let lease = borrow(&cancel).await?;
    let result = tokio::spawn(
        async move {
            let _lease = lease;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            // Keep the receipt alive after requester drop so physical work keeps its slot.
            work(cancel).await
        }
        .in_current_span(),
    );
    result
        .await
        .map_err(|error| failure("default executor operation failed", error))?
}

pub(crate) async fn blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    work: impl FnOnce(CancellationToken) -> Result<T> + Send + 'static,
) -> Result<T> {
    let span = tracing::Span::current();
    run(cancel, move |active| async move {
        super::blocking::spawn((), move || {
            span.in_scope(|| {
                if active.is_cancelled() {
                    return Err(cancelled());
                }
                work(active)
            })
        })
        .await
        .map_err(|error| failure("default executor worker failed", error))?
    })
    .await
}

#[async_trait::async_trait]
impl Shutdown for Executor {
    async fn shutdown(&self) -> Result<()> {
        {
            *self.closed.lock().unwrap() = true;
            self.slots.close();
        }
        self.jobs.close();
        self.jobs.wait().await;
        Ok(())
    }
}

fn closed() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "default executor is closed")
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "default executor operation cancelled")
}

fn failure(detail: &str, error: impl Into<anyhow::Error>) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Internal,
        detail: detail.into(),
        source: Some(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn dropping_a_waiter_keeps_a_running_worker_and_skips_cancelled_queue_entries() {
        let pool = current();
        let cancel = CancellationToken::new();
        let mut occupied = Vec::new();
        for _ in 1..workers() {
            occupied.push(borrow(&cancel).await.unwrap());
        }
        let (entered, running) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        let worker = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                blocking(&cancel, move |active| {
                    entered.send(active.clone()).unwrap();
                    finish.blocking_recv().unwrap();
                    assert!(active.is_cancelled());
                    Ok(())
                })
                .await
            }
        });
        let active = running.await.unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(active.is_cancelled());
        let rejected = cancel.child_token();
        let queued = blocking(&rejected, |_| -> Result<()> {
            panic!("cancelled work entered")
        });
        tokio::pin!(queued);
        assert!(futures_util::poll!(queued.as_mut()).is_pending());
        rejected.cancel();
        assert_eq!(queued.await.unwrap_err().kind, ErrorKind::Cancelled);

        let successor = blocking(&cancel, |_| Ok(42));
        tokio::pin!(successor);
        assert!(futures_util::poll!(successor.as_mut()).is_pending());
        release.send(()).unwrap();
        assert_eq!(successor.await.unwrap(), 42);
        drop(occupied);
        pool.shutdown().await.unwrap();
        assert_eq!(
            blocking(&cancel, |_| Ok(())).await.unwrap_err().kind,
            ErrorKind::Unavailable
        );
    }

    #[tokio::test]
    async fn active_work_drains_after_close_and_other_runtimes_own_independent_slots() {
        let pool = current();
        assert!(Arc::ptr_eq(
            &pool,
            &tokio::spawn(async { current() }).await.unwrap()
        ));
        let peer = std::thread::spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async { current() })
        })
        .join()
        .unwrap();
        assert!(!Arc::ptr_eq(&pool, &peer));
        let cancel = CancellationToken::new();
        let (entered, running) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        let work = blocking(&cancel, move |_| {
            entered.send(()).unwrap();
            finish.blocking_recv().unwrap();
            Ok(())
        });
        tokio::pin!(work);
        assert!(futures_util::poll!(work.as_mut()).is_pending());
        running.await.unwrap();
        let shutdown = pool.shutdown();
        tokio::pin!(shutdown);
        assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
        release.send(()).unwrap();
        work.await.unwrap();
        shutdown.await.unwrap();
    }
}
