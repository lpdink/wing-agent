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
