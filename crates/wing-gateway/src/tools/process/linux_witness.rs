use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek},
    os::{fd::AsRawFd, unix::fs::FileExt},
};

use super::{bad_stat, parse_fork_count, proc_number, proc_stat_fields, proc_stat_live, vanished};

pub(super) fn empty_session(mut proc_root: File, session: i32) -> io::Result<bool> {
    let proc_path = format!("/proc/self/fd/{}", proc_root.as_raw_fd());
    let mut witnesses = HashMap::<i32, File>::new();
    let mut stat = Vec::new();
    let mut counter = File::open(format!("{proc_path}/stat"))?;
    let mut counts = String::new();
    let mut entries = Vec::new();
    let mut pids = Vec::new();
    for _ in 0..12 {
        proc_root.rewind()?;
        let before = generation(&mut counter, &mut counts)?;
        publication_barrier()?;
        directory_snapshot(&proc_root, &mut entries)?;
        publication_barrier()?;
        let stable = before == generation(&mut counter, &mut counts)?;
        snapshot_pids(&entries, &mut pids)?;
        pids.sort_unstable();
        witnesses.retain(|pid, _| pids.binary_search(pid).is_ok());

        if stable && pids.iter().all(|pid| witnesses.contains_key(pid)) {
            let invalid = pids.iter().rev().find(|&pid| {
                // A fresh read uses the original proc inode's PID, even after numeric reuse.
                !matches!(witnesses[pid].read_at(&mut [0], 0), Ok(1))
            });
            let Some(invalid) = invalid else {
                return Ok(true);
            };
            witnesses.remove(invalid);
        }

        // Refresh only unknown generations. A changed window can supply hints, never an absence proof.
        for &pid in &pids {
            if witnesses.contains_key(&pid) {
                continue;
            }
            match read_candidate(&proc_path, pid, &mut stat) {
                Ok(file) if negative(&stat, pid, session)? => {
                    witnesses.insert(pid, file);
                }
                Ok(_) => return Ok(false),
                Err(error) if vanished(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(false)
}

fn read_candidate(proc_path: &str, pid: i32, stat: &mut Vec<u8>) -> io::Result<File> {
    let mut file = File::open(format!("{proc_path}/{pid}/stat"))?;
    stat.clear();
    file.read_to_end(stat)?;
    Ok(file)
}

fn negative(stat: &[u8], pid: i32, session: i32) -> io::Result<bool> {
    let mut fields = proc_stat_fields(stat)?;
    let state = fields.next().ok_or_else(bad_stat)?;
    let sid = proc_number(fields.clone().nth(2))?;
    // Only setsid on the process whose own ID equals the session number can create that SID.
    Ok((sid != session && pid != session) || !proc_stat_live(state, fields.nth(16))?)
}

fn generation(counter: &mut File, buffer: &mut String) -> io::Result<u64> {
    counter.rewind()?;
    buffer.clear();
    counter.read_to_string(buffer)?;
    parse_fork_count(buffer)
}

fn publication_barrier() -> io::Result<()> {
    // Linux negative-PGID lookup takes tasklist_lock even for this unallocatable PID.
    // It fences PID publication against total_forks, which is incremented before the write unlock.
    let result = unsafe { libc::kill(-i32::MAX, 0) };
    if result == -1 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        };
    }
    Err(io::Error::other("unexpected process group at PID limit"))
}

fn directory_snapshot(dir: &File, entries: &mut Vec<u8>) -> io::Result<()> {
    entries.clear();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let size = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dir.as_raw_fd(),
                chunk.as_mut_ptr(),
                chunk.len(),
            )
        };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            return Ok(());
        }
        entries.extend_from_slice(&chunk[..size as usize]);
    }
}

fn snapshot_pids(mut entries: &[u8], pids: &mut Vec<i32>) -> io::Result<()> {
    // linux_dirent64 gives record length at offset 16 and the name at offset 19.
    pids.clear();
    while !entries.is_empty() {
        let length = entries.get(16..18).ok_or_else(bad_stat)?;
        let length = u16::from_ne_bytes([length[0], length[1]]) as usize;
        let bytes = entries.get(19..length).ok_or_else(bad_stat)?;
        let name = &bytes[..memchr::memchr(0, bytes).ok_or_else(bad_stat)?];
        if let Ok(pid) = proc_number(Some(name)) {
            pids.push(pid);
        }
        entries = &entries[length..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_evidence_requires_an_outside_session_or_fully_exited_process() {
        let stat = |state, threads, sid| {
            format!("123 (shell) {state} 1 39 {sid} 0 0 0 0 0 0 0 0 0 0 0 0 0 {threads} 0 0")
        };
        let exclude = |state, threads, sid, pid| {
            negative(stat(state, threads, sid).as_bytes(), pid, 23).unwrap()
        };
        assert!(exclude('S', 1, 40, 123));
        assert!(!exclude('S', 1, 40, 23));
        assert!(!exclude('S', 1, 23, 123));
        assert!(!exclude('Z', 2, 23, 123));
        assert!(exclude('Z', 1, 23, 123));
    }

    #[test]
    fn full_witness_scan_crosses_the_old_directory_and_descriptor_caps() {
        let proc = tempfile::tempdir().unwrap();
        let session = 10_000;
        std::fs::write(proc.path().join("stat"), "processes 12\n").unwrap();
        for pid in 1..=3000 {
            let dir = proc.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("stat"), format!("{pid} (worker) S 1 2 2 0 0")).unwrap();
        }
        let open = || File::open(proc.path()).unwrap();
        match empty_session(open(), session) {
            Ok(empty) => assert!(empty),
            Err(error) if error.raw_os_error() == Some(libc::EMFILE) => {
                eprintln!("process witness: OS descriptor limit reached while opening the fixture");
            }
            Err(error) => panic!("unexpected witness scan error: {error}"),
        }
        let dir = proc.path().join("4");
        std::fs::write(
            dir.join("stat"),
            format!("4 (worker) S 1 2 {session} 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0"),
        )
        .unwrap();
        assert!(!empty_session(open(), session).unwrap());
    }

    #[test]
    fn prepared_proc_handle_observes_zombie_until_real_reap() {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while super::super::exited(pid).unwrap().is_none() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut stat = File::open(format!("/proc/{pid}/stat")).unwrap();
        let mut initial = Vec::new();
        stat.read_to_end(&mut initial).unwrap();
        assert!(negative(&initial, pid, unsafe { libc::getsid(pid) }).unwrap());
        assert_eq!(stat.read_at(&mut [0], 0).unwrap(), 1);
        assert!(child.wait().unwrap().success());
        assert!(vanished(&stat.read_at(&mut [0], 0).unwrap_err()));
    }
}
