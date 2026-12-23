use std::{io, process::Command};

use super::{Members, Scan, confirm_empty};

#[repr(C)]
struct Identity {
    bsd: libc::proc_bsdinfo,
    _uuid: [u8; 16],
    generation: u64,
    _parent_generation: u64,
    version: i32,
    _parent_version: i32,
    _reserved: [u64; 2],
}

fn identity(pid: i32) -> io::Result<Identity> {
    // XNU flavor 18 returns BSD state and generation; arg=1 includes unreaped zombies.
    const BSD_WITH_ID: i32 = 18;
    let mut info = std::mem::MaybeUninit::<Identity>::uninit();
    let size = std::mem::size_of::<Identity>() as i32;
    let result = unsafe { libc::proc_pidinfo(pid, BSD_WITH_ID, 1, info.as_mut_ptr().cast(), size) };
    if result == size {
        Ok(unsafe { info.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

fn group_members(group: i32) -> io::Result<(usize, bool)> {
    const GROUP_ONLY: u32 = 2;
    let mut bytes =
        unsafe { libc::proc_listpids(GROUP_ONLY, group as u32, std::ptr::null_mut(), 0) };
    loop {
        if bytes <= 0 {
            return Err(io::Error::last_os_error());
        }
        let mut pids = vec![0i32; bytes as usize / std::mem::size_of::<i32>()];
        let used = unsafe {
            libc::proc_listpids(GROUP_ONLY, group as u32, pids.as_mut_ptr().cast(), bytes)
        };
        if used < 0 {
            return Err(io::Error::last_os_error());
        }
        if used == bytes {
            bytes = bytes
                .checked_mul(2)
                .ok_or_else(|| io::Error::other("Darwin process list is too large"))?;
            continue;
        }
        let mut live = 0;
        let members = &pids[..used as usize / std::mem::size_of::<i32>()];
        for &pid in members {
            match identity(pid) {
                Ok(info) if info.bsd.pbi_pgid == group as u32 && info.bsd.pbi_status != SZOMB => {
                    live += 1
                }
                Ok(_) => {}
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => return Err(error),
            }
        }
        return Ok((live, members.iter().any(|pid| *pid != group)));
    }
}

const SZOMB: u32 = 5;

pub(super) fn scan_members(owner: Members, signal: Option<i32>) -> io::Result<Scan> {
    if let Members::Group(group) = owner {
        let leader_exited = super::exited(group)?.is_some();
        let (live, other) = group_members(group)?;
        if live != 0 || (!other && leader_exited) {
            return Ok(Scan::Count(live));
        }
    }
    let list = Command::new("/bin/ps")
        .args(["-ax", "-o", "pid="])
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let generation = identity(list.id() as i32);
    let output = list.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps did not list PTY processes"));
    }
    let mut live = 0;
    for pid in String::from_utf8_lossy(&output.stdout)
        .split_ascii_whitespace()
        .filter_map(|pid| pid.parse::<i32>().ok())
    {
        if !owner.includes(pid) {
            continue;
        }
        let info = match identity(pid) {
            Ok(info) => info,
            Err(_) if !owner.includes(pid) => continue,
            Err(error) => return Err(error),
        };
        if info.bsd.pbi_status == SZOMB || !owner.includes(pid) {
            continue;
        }
        if let Some(signal) = signal {
            signal_member(pid, info.version, signal)?;
        }
        live += 1;
    }
    if live > 0 {
        return Ok(Scan::Count(live));
    }
    // XNU assigns consecutive unique IDs on fork, including the two observer commands.
    confirm_empty(0, generation?.generation + 1, || {
        let mut witness = Command::new("/usr/bin/true").spawn()?;
        let generation = identity(witness.id() as i32);
        witness.wait()?;
        Ok(generation?.generation)
    })
}

type Signal = unsafe extern "C" fn(*mut [u32; 8], i32) -> i32;

fn signal_function() -> io::Result<Signal> {
    let symbol =
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"proc_signal_with_audittoken".as_ptr()) };
    if symbol.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Darwin process identity signalling is unavailable",
        ));
    }
    Ok(unsafe { std::mem::transmute::<*mut libc::c_void, Signal>(symbol) })
}

pub(super) fn verify_signalling() -> io::Result<()> {
    signal_function()?;
    identity(std::process::id() as i32)?;
    Ok(())
}

fn signal_member(pid: i32, version: i32, signal: i32) -> io::Result<()> {
    let send = signal_function()?;
    // XNU validates token.val[5] (PID) and token.val[7] (PID generation) before signalling.
    let mut token = [0; 8];
    token[5] = pid as u32;
    token[7] = version as u32;
    match unsafe { send(&mut token, signal) } {
        0 | libc::ESRCH => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_witness_identity_survives_exit_until_reap() {
        let mut witness = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = witness.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while super::super::exited(pid).unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(identity(pid).unwrap().generation > 0);
        assert!(witness.wait().unwrap().success());
    }

    #[test]
    fn kernel_rejects_signal_to_recycled_process_identity() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let info = identity(pid).unwrap();
        signal_member(pid, info.version.wrapping_add(1), libc::SIGKILL).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        signal_member(pid, info.version, libc::SIGKILL).unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
