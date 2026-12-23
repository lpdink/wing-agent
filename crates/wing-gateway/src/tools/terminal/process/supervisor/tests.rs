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

#[test]
fn pending_protocol_preserves_exit_and_replaces_the_fault_status() {
    let launch = Launch::new().unwrap();
    let peer = launch.peer.try_clone().unwrap();
    let send_packet = |packet| send(peer.as_raw_fd(), packet).unwrap();
    send_packet([PID, 123, 0]);
    let (pid, supervisor) = launch.started().unwrap();
    assert_eq!(pid, 123);
    assert_eq!(receive(peer.as_raw_fd(), 0).unwrap(), [START, 0, 0]);
    send_packet([EXIT, 0, libc::SIGTERM]);
    send_packet([PENDING, libc::EIO, 0]);
    let progress = supervisor.progress().unwrap();
    assert_eq!(progress.error, Some(libc::EIO));
    assert_eq!(progress.exit.unwrap().signal, Some(libc::SIGTERM));
    assert!(!progress.done);
    send_packet([PENDING, 0, 0]);
    send_packet([DONE, 0, 0]);
    drop(peer);
    let progress = supervisor.progress().unwrap();
    assert!(progress.error.is_none() && progress.done);
    assert_eq!(progress.exit.unwrap().signal, Some(libc::SIGTERM));
}

#[test]
fn split_proc_children_and_invalid_pids_never_fake_a_complete_snapshot() {
    use std::io::{Seek, Write};

    for (text, expected) in [
        ("12 34", Some(vec![12, 34])),
        ("2147483648 ", None),
        ("12 invalid", None),
    ] {
        let mut data = tempfile::tempfile().unwrap();
        data.write_all(&vec![b' '; 4095]).unwrap();
        data.write_all(text.as_bytes()).unwrap();
        data.rewind().unwrap();
        let mut seen = Vec::new();
        let result = read_children(data.as_raw_fd(), &mut |pid| {
            seen.push(pid);
            Ok(())
        });
        if let Some(expected) = expected {
            assert_eq!(result.unwrap(), expected.len());
            assert_eq!(seen, expected);
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }
    let unopened = read_children(-1, &mut |_| unreachable!()).unwrap_err();
    assert_eq!(unopened.raw_os_error(), Some(libc::EBADF));
}

#[test]
fn closed_control_socket_also_settles_an_unstarted_shell() {
    let launch = Launch::new().unwrap();
    let peer = launch.peer.try_clone().unwrap();
    let owner = std::thread::spawn(move || {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        supervise(peer.as_raw_fd(), pid).unwrap();
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    });
    let [PID, pid, 0] = receive(launch.control.as_raw_fd(), 0).unwrap() else {
        panic!("supervisor handshake missing");
    };
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    drop(launch);
    owner.join().unwrap();
}

#[test]
fn malformed_owner_messages_and_a_lost_owner_are_visible_errors() {
    let invalid = Launch::new().unwrap();
    send(invalid.peer(), [DONE, 0, 0]).unwrap();
    assert!(
        invalid
            .started()
            .err()
            .unwrap()
            .to_string()
            .contains("handshake")
    );

    let launch = Launch::new().unwrap();
    let peer = launch.peer.try_clone().unwrap();
    send(peer.as_raw_fd(), [PID, 1, 0]).unwrap();
    let (_, supervisor) = launch.started().unwrap();
    assert_eq!(receive(peer.as_raw_fd(), 0).unwrap(), [START, 0, 0]);
    send(peer.as_raw_fd(), [99, 0, 0]).unwrap();
    assert!(
        supervisor
            .progress()
            .err()
            .unwrap()
            .to_string()
            .contains("invalid")
    );
    drop(peer);
    assert_eq!(
        supervisor.progress().err().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        supervisor.close().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}
