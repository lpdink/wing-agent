use std::time::Duration;

use super::*;

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn cancelled_waiter_cannot_end_running_work_before_shutdown() {
    let jobs = Arc::new(Jobs::new(CancellationToken::new()));
    let cancel = CancellationToken::new();
    let (entered, inside) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let (finished, physical_result) = oneshot::channel();
    let mut work = Box::pin(jobs.run(&cancel, move || {
        entered.send(()).unwrap();
        gate.recv_timeout(WAIT).unwrap();
        finished.send(()).unwrap();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut work).is_pending());
    tokio::time::timeout(WAIT, inside).await.unwrap().unwrap();
    cancel.cancel();
    drop(work);

    let mut shutdown = Box::pin(jobs.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert_eq!(
        jobs.run(&CancellationToken::new(), || -> Result<()> {
            panic!("new work during shutdown")
        })
        .await
        .unwrap_err()
        .kind,
        ErrorKind::Cancelled
    );
    release.send(()).unwrap();
    tokio::time::timeout(WAIT, shutdown).await.unwrap().unwrap();
    physical_result.await.unwrap();
    assert_eq!(jobs.blocking.state.lock().unwrap().active, 0);
    assert!(jobs.blocking.workers.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn retiring_worker_cannot_accept_cleanup_after_real_spawn_failure() {
    const CHILD: &str = "WING_TEST_STORAGE_RETIRING_WORKER";
    if std::env::var_os(CHILD).is_none() {
        let uid_map = std::fs::read_to_string("/proc/self/uid_map").unwrap();
        if unsafe { libc::getuid() == 0 } && uid_map.split_whitespace().take(2).eq(["0", "0"]) {
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "storage::executor::tests::retiring_worker_cannot_accept_cleanup_after_real_spawn_failure", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let blocking = Blocking::new();
    let state = blocking.state.clone();
    state.lock().unwrap().active = 1;
    let physical = blocking.workers.token();
    let (finish, working) = mpsc::channel();
    let (retiring, retired) = mpsc::channel();
    let (release, exit) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _physical = physical;
        Blocking::drain(
            &state,
            Box::new(move || {
                working.recv_timeout(WAIT).unwrap();
                panic!("accepted storage work panicked");
            }),
        );
        retiring.send(()).unwrap();
        exit.recv_timeout(WAIT).unwrap();
    });
    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut original) },
        0
    );
    let blocked = libc::rlimit {
        rlim_cur: 0,
        ..original
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &blocked) }, 0);
    let (cleaned, cleanup_done) = mpsc::channel();
    let receipt = blocking
        .start(
            move || {
                cleaned.send(()).unwrap();
                Ok(())
            },
            None,
        )
        .unwrap();
    assert_eq!(blocking.state.lock().unwrap().cleanup.len(), 1);
    drop(receipt);
    finish.send(()).unwrap();
    retired.recv_timeout(WAIT).unwrap();
    assert_eq!(cleanup_done.try_recv(), Ok(()));
    assert!(!blocking.workers.is_empty());
    assert_eq!(blocking.state.lock().unwrap().active, 0);
    let refusal = blocking.start(
        || -> Result<()> { panic!("cleanup does not have an owner") },
        None,
    );
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &original) }, 0);
    let error = refusal.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert_eq!(
        error
            .source
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(libc::EAGAIN)
    );
    assert!(blocking.state.lock().unwrap().cleanup.is_empty());
    let next = blocking.start(|| Ok("fresh worker"), None).unwrap();
    assert_eq!(next.blocking_recv().unwrap().unwrap(), "fresh worker");
    release.send(()).unwrap();
    worker.join().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(blocking.shutdown()).unwrap();
    assert_eq!(blocking.state.lock().unwrap().active, 0);
}
