use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    thread,
};

use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

pub(super) struct Blocking<T>(io::Result<oneshot::Receiver<io::Result<T>>>);

impl<T: Send + 'static> Blocking<T> {
    pub fn spawn(tasks: &TaskTracker, work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (reply, result) = oneshot::channel();
        let tracked = tasks.token();
        // These operations are independent of Python's default executor. Drain tracks the work
        // through physical completion even when its waiter disconnects.
        let started = thread::Builder::new()
            .name("wing-terminal".into())
            .spawn(move || {
                let _tracked = tracked;
                if reply.is_closed() {
                    return;
                }
                let outcome = catch_unwind(AssertUnwindSafe(work)).map_err(|panic| {
                    let detail = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("unknown panic");
                    io::Error::other(format!("terminal worker panicked: {detail}"))
                });
                let _ = reply.send(outcome);
            });
        Self(started.map(|_| result))
    }

    pub async fn join(self) -> io::Result<T> {
        self.0?.await.map_err(io::Error::other)?
    }
}
