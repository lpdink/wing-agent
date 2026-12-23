use std::{
    process::Command,
    time::{Duration, Instant},
};

use super::*;

#[test]
fn reports_real_exit_and_keeps_the_leader_until_release() {
    let launch = Launch::new().unwrap();
    let peer = launch.peer.try_clone().unwrap();
    let owner = std::thread::spawn(move || {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 17"])
            .spawn()
            .unwrap();
        supervise(peer.as_raw_fd(), child.id() as i32).unwrap();
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    });
    let (pid, supervisor) = launch.started().unwrap();
    let wait_for = |finished: fn(Progress) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let progress = supervisor.progress().unwrap();
            if finished(progress) {
                return progress;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert_eq!(
        wait_for(|state| state.exit.is_some()).exit.unwrap().code,
        Some(17)
    );
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    supervisor.reap().unwrap();
    assert!(wait_for(|state| state.reaped).exit.is_some());
    supervisor.release().unwrap();
    owner.join().unwrap();
    assert!(supervisor.progress().unwrap().done);
}

#[test]
fn closes_after_a_real_child_exits() {
    let launch = Launch::new().unwrap();
    let peer = launch.peer.try_clone().unwrap();
    let owner = std::thread::spawn(move || {
        let mut child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        supervise(peer.as_raw_fd(), child.id() as i32).unwrap();
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    });
    let (_, supervisor) = launch.started().unwrap();
    supervisor.close().unwrap();
    owner.join().unwrap();
    let progress = supervisor.progress().unwrap();
    assert!(progress.done);
    assert_eq!(progress.exit.unwrap().signal, Some(libc::SIGTERM));
}
