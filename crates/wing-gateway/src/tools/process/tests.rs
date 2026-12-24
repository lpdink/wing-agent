use super::*;

#[test]
fn rejected_proc_views_cannot_supply_an_absence_witness() {
    assert!(verify_pid_namespace("Pid:\t42\nNSpid:\t42\n", 42).is_ok());
    for status in ["Pid:\t42", "NSpid:\t100 42", "NSpid:\t42 1", "NSpid:\t41"] {
        assert!(
            verify_pid_namespace(status, 42)
                .unwrap_err()
                .to_string()
                .contains("PID namespace")
        );
    }
    let fdinfo = "pos:\t0\nmnt_id:\t29\n";
    let good = "29 1 0:22 / /proc rw - proc proc rw,hidepid=off";
    assert!(verify_proc_mount(fdinfo, good).is_ok());
    for mount in [
        good.replace("hidepid=off", "hidepid=2"),
        good.replace("29 1", "50 1"),
        good.replace("- proc proc", "- tmpfs tmpfs"),
    ] {
        assert!(
            verify_proc_mount(fdinfo, &mount)
                .unwrap_err()
                .to_string()
                .contains("unrestricted")
        );
    }
    assert!(verify_proc_mount("pos:\t0\n", good).is_err());
    assert_eq!(
        parse_fork_count("ctxt 10\nprocesses 44356\nprocs_running 40\n").unwrap(),
        44356
    );
    for stat in [
        "procs_running 3",
        "processes overwritten",
        "processes 18446744073709551616",
    ] {
        assert_eq!(
            parse_fork_count(stat).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[tokio::test]
async fn fallback_group_census_and_signals_stay_with_the_original_group() {
    use std::time::Duration;

    let mut command = tokio::process::Command::new("/bin/sleep");
    command.arg("10").process_group(0).kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let id = child.id().unwrap() as i32;
    let group = Group { id, handle: None };
    assert!(!group.is_empty().await.unwrap());
    group.signal(libc::SIGTERM).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while exited(id).unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(group.is_empty().await.unwrap());
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGTERM));
}

#[test]
fn a_missing_process_is_never_signaled_as_a_membership_match() {
    let missing = i32::MAX;
    assert_eq!(
        exited(missing).err().unwrap().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert_eq!(
        pidfd(missing).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(signal_member(missing, Members::Group(missing), 0).is_ok());
    assert!(signal_group(missing, 0).is_ok());
}

#[tokio::test]
async fn anchored_census_distinguishes_an_unreaped_zombie_from_a_live_member() {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "exec sleep 30"])
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let pid = child.id().unwrap() as i32;
    let group = Group::new(pid);
    assert!(!group.is_empty().await.unwrap());
    group.signal(libc::SIGKILL).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while exited(pid).unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    if let Some(handle) = &group.handle {
        assert!(signal_fd(handle, 0, PIDFD_SIGNAL_PROCESS_GROUP).unwrap());
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !group.is_empty().await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    child.wait().await.unwrap();
}
