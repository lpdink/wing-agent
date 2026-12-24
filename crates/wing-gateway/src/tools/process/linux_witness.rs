use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek},
    os::{fd::AsRawFd, unix::fs::FileExt},
};

use super::{bad_stat, parse_fork_count, proc_number, proc_stat_fields, proc_stat_live, vanished};

pub(super) fn empty_session(mut proc_root: File, session: i32) -> io::Result<bool> {
    let proc_path = format!("/proc/self/fd/{}", proc_root.as_raw_fd());
    let mut witnesses = HashMap::new();
    let mut stat = Vec::new();
    for entry in std::fs::read_dir(&proc_path)? {
        let entry = entry?;
        let Ok(pid) = proc_number(Some(entry.file_name().as_encoded_bytes())) else {
            continue;
        };
        let handle = File::open(entry.path().join("stat")).and_then(|mut file| {
            stat.clear();
            file.read_to_end(&mut stat)?;
            Ok(file)
        });
        match handle {
            Ok(file) if negative(&stat, pid, session)? => {
                witnesses.insert(pid, file);
            }
            Ok(_) => {}
            Err(error) if vanished(&error) => {}
            Err(error) => return Err(error),
        }
    }

    let mut counter = File::open(format!("{proc_path}/stat"))?;
    let mut counts = String::new();
    let mut entries = vec![0; 64 * 1024];
    proc_root.rewind()?;
    let before = generation(&mut counter, &mut counts)?;
    publication_barrier()?;
    let Some(size) = directory_snapshot(&proc_root, &mut entries)? else {
        return Ok(false);
    };
    publication_barrier()?;
    if before != generation(&mut counter, &mut counts)? {
        return Ok(false);
    }

    all_snapshot_pids(&entries[..size], |pid| {
        // A fresh read uses the original proc inode's PID, even after numeric reuse.
        witnesses
            .get(&pid)
            .is_some_and(|file| matches!(file.read_at(&mut [0], 0), Ok(1)))
    })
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

fn directory_snapshot(dir: &File, mut space: &mut [u8]) -> io::Result<Option<usize>> {
    let capacity = space.len();
    while !space.is_empty() {
        let size = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dir.as_raw_fd(),
                space.as_mut_ptr(),
                space.len(),
            )
        };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            return Ok(Some(capacity - space.len()));
        }
        space = &mut space[size as usize..];
    }
    Ok(None)
}

fn all_snapshot_pids(mut entries: &[u8], mut known: impl FnMut(i32) -> bool) -> io::Result<bool> {
    // linux_dirent64 gives record length at offset 16 and the name at offset 19.
    while !entries.is_empty() {
        let [low, high] = entries.get(16..18).ok_or_else(bad_stat)? else {
            return Err(bad_stat());
        };
        let length = u16::from_ne_bytes([*low, *high]) as usize;
        let bytes = entries.get(19..length).ok_or_else(bad_stat)?;
        let name = &bytes[..memchr::memchr(0, bytes).ok_or_else(bad_stat)?];
        if let Ok(pid) = proc_number(Some(name))
            && !known(pid)
        {
            return Ok(false);
        }
        entries = &entries[length..];
    }
    Ok(true)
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
