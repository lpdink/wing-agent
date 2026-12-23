use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::Mutex,
};

use super::Exit;

const START: i32 = 1;
const CLOSE: i32 = 2;
const REAP: i32 = 3;
const RELEASE: i32 = 4;
const PID: i32 = 5;
const EXIT: i32 = 6;
const REAPED: i32 = 7;
const DONE: i32 = 8;
const PENDING: i32 = 9;
const CENSUS: i32 = 10;
const CONFIRMED: i32 = 11;
const GRACE_MS: i64 = 1000;

type Packet = [i32; 3];

pub(super) struct Launch {
    control: OwnedFd,
    peer: OwnedFd,
}

impl Launch {
    pub(super) fn new() -> io::Result<Self> {
        std::fs::File::open("/proc/thread-self/children")?;
        let mut fds = [0; 2];
        cvt(unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        })?;
        Ok(Self {
            control: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            peer: unsafe { OwnedFd::from_raw_fd(fds[1]) },
        })
    }

    pub(super) fn peer(&self) -> RawFd {
        self.peer.as_raw_fd()
    }

    pub(super) fn started(self) -> io::Result<(i32, Supervisor)> {
        drop(self.peer);
        let fd = self.control.as_raw_fd();
        let [PID, pid, _] = receive(fd, 0)? else {
            return Err(io::Error::other("invalid terminal supervisor handshake"));
        };
        send(fd, [START, 0, 0])?;
        Ok((
            pid,
            Supervisor {
                control: self.control,
                progress: Mutex::default(),
            },
        ))
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Progress {
    pub(super) exit: Option<Exit>,
    pub(super) reaped: bool,
    pub(super) done: bool,
    pub(super) error: Option<i32>,
    pub(super) census: bool,
}

pub(super) struct Supervisor {
    control: OwnedFd,
    progress: Mutex<Progress>,
}

impl Supervisor {
    pub(super) fn progress(&self) -> io::Result<Progress> {
        let mut progress = self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match receive(self.control.as_raw_fd(), libc::MSG_DONTWAIT) {
                Ok([EXIT, code, 0]) => {
                    progress.exit = Some(Exit {
                        code: Some(code),
                        signal: None,
                    })
                }
                Ok([EXIT, _, signal]) => {
                    progress.exit = Some(Exit {
                        code: None,
                        signal: Some(signal),
                    })
                }
                Ok([REAPED, _, _]) => progress.reaped = true,
                Ok([DONE, _, _]) => progress.done = true,
                Ok([PENDING, 0, _]) => progress.error = None,
                Ok([PENDING, error, _]) => progress.error = Some(error),
                Ok([CENSUS, _, _]) => progress.census = true,
                Ok(_) => return Err(io::Error::other("invalid terminal supervisor status")),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock || progress.done => {
                    return Ok(*progress);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn close(&self) -> io::Result<()> {
        send(self.control.as_raw_fd(), [CLOSE, 0, 0])
    }

    pub(super) fn reap(&self) -> io::Result<()> {
        send(self.control.as_raw_fd(), [REAP, 0, 0])
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        send(self.control.as_raw_fd(), [CONFIRMED, 0, 0])
    }

    pub(super) fn release(&self) -> io::Result<()> {
        send(self.control.as_raw_fd(), [RELEASE, 0, 0])
    }
}

fn send(fd: RawFd, packet: Packet) -> io::Result<()> {
    let size = std::mem::size_of::<Packet>();
    let result = unsafe {
        libc::send(
            fd,
            packet.as_ptr().cast(),
            size,
            libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
        )
    };
    if result == size as isize {
        Ok(())
    } else if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn receive(fd: RawFd, flags: i32) -> io::Result<Packet> {
    let mut packet = [0; 3];
    let size = std::mem::size_of::<Packet>();
    let result = unsafe { libc::recv(fd, packet.as_mut_ptr().cast(), size, flags) };
    if result == size as isize {
        Ok(packet)
    } else if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

fn cvt(result: i32) -> io::Result<i32> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

// Only the shell branch returns to Rust's exec hook. The other branch uses stack data and syscalls.
pub(super) fn fork_shell(peer: RawFd) -> io::Result<()> {
    cvt(unsafe { libc::setpgid(0, 0) })?;
    cvt(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    cvt(unsafe { libc::syscall(libc::SYS_close_range, u32::MAX, u32::MAX, 0_u32) } as i32)?;
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_DFL;
    cvt(unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) })?;
    let pid =
        cvt(
            unsafe { libc::syscall(libc::SYS_clone, libc::SIGCHLD as libc::c_long, 0, 0, 0, 0) }
                as i32,
        )?;
    if pid == 0 {
        return Ok(());
    }
    let fd = 3;
    if peer != fd && unsafe { libc::dup2(peer, fd) } < 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::_exit(1);
        }
    }
    unsafe {
        if libc::syscall(libc::SYS_close_range, 4_u32, u32::MAX, 0_u32) < 0 {
            libc::kill(pid, libc::SIGKILL);
            libc::_exit(1);
        }
        libc::prctl(libc::PR_SET_NAME, c"wing-pty-owner".as_ptr(), 0, 0, 0);
        libc::close(0);
        libc::close(1);
        libc::close(2);
    }
    let result = supervise(fd, pid);
    unsafe {
        libc::_exit(i32::from(result.is_err()));
    }
}

fn waitable(pid: i32) -> io::Result<Option<libc::siginfo_t>> {
    let mut info = std::mem::MaybeUninit::zeroed();
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL;
    cvt(unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, info.as_mut_ptr(), flags) })?;
    let info: libc::siginfo_t = unsafe { info.assume_init() };
    Ok((unsafe { info.si_pid() } != 0).then_some(info))
}

fn millis() -> i64 {
    let mut instant = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut instant);
    }
    instant.tv_sec * 1000 + instant.tv_nsec / 1_000_000
}

fn supervise(fd: RawFd, shell: i32) -> io::Result<()> {
    let mut started = false;
    let mut disconnected = send(fd, [PID, shell, 0]).is_err();
    let mut exiting_at = None;
    let mut close_at = None;
    let mut reap = false;
    let mut reaped = false;
    let mut release = false;
    let mut last_error = None;
    let mut census = false;
    let mut confirmed = false;
    loop {
        let now = millis();
        let mut reader = libc::pollfd {
            fd: if disconnected { -1 } else { fd },
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut reader, 1, 20) };
        if reader.revents != 0 {
            match receive(fd, libc::MSG_DONTWAIT) {
                Ok([START, _, _]) => started = true,
                Ok([CLOSE, _, _]) => {
                    close_at.get_or_insert(now);
                }
                Ok([REAP, _, _]) => reap = true,
                Ok([RELEASE, _, _]) => release = true,
                Ok([CONFIRMED, _, _]) if census => confirmed = true,
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => disconnected = true,
            }
        }
        if exiting_at.is_none()
            && let Some(info) = waitable(shell)?
        {
            let status = unsafe { info.si_status() };
            let packet = if info.si_code == libc::CLD_EXITED {
                [EXIT, status, 0]
            } else {
                [EXIT, 0, status]
            };
            exiting_at = Some(now);
            if !disconnected && send(fd, packet).is_err() {
                disconnected = true;
            }
        }
        // A failed exec leaves std's caller waiting for us without a START packet.
        if !started && exiting_at.is_some_and(|at| now - at >= GRACE_MS) {
            close_at.get_or_insert(now);
        }
        if disconnected && close_at.is_none() {
            if reap || release {
                release = true;
            } else {
                close_at = Some(now);
            }
        }
        if (reap || release) && exiting_at.is_some() && !reaped {
            reap_child(shell)?;
            reaped = true;
            if !disconnected && send(fd, [REAPED, 0, 0]).is_err() {
                disconnected = true;
            }
        }
        let adopted = reap_adopted(shell);
        let mut done = release && reaped;
        if let Some(at) = close_at {
            let elapsed = now - at;
            let signal = if elapsed < GRACE_MS {
                0
            } else if elapsed < 2 * GRACE_MS {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            };
            // No process can join an existing session once its last live member has exited.
            let settlement = if confirmed {
                Ok(Settlement::Empty)
            } else if census {
                // Only the gateway may settle now. It can be using the pinned numeric SID.
                Ok(Settlement::Waiting)
            } else {
                adopted.and_then(|()| session_state(shell, signal))
            };
            match settlement {
                // The shell can become waitable during the census, after our exit-status poll.
                Ok(Settlement::Empty) if exiting_at.is_some() => {
                    reap_child(shell)?;
                    done = true;
                }
                Ok(Settlement::Census) if elapsed >= GRACE_MS && !census && !disconnected => {
                    if send(fd, [CENSUS, 0, 0]).is_ok() {
                        census = true;
                    }
                }
                Ok(_) => {
                    if !disconnected && last_error.is_some() && send(fd, [PENDING, 0, 0]).is_ok() {
                        last_error = None;
                    }
                }
                Err(error) => {
                    let errno = error.raw_os_error().unwrap_or(libc::EIO);
                    if !disconnected
                        && last_error != Some(errno)
                        && send(fd, [PENDING, errno, 0]).is_ok()
                    {
                        last_error = Some(errno);
                    }
                }
            }
        }
        if done {
            if !disconnected {
                send(fd, [DONE, 0, 0])?;
            }
            return Ok(());
        }
    }
}

fn reap_child(pid: i32) -> io::Result<()> {
    loop {
        match cvt(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::__WALL) }) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map(|_| ()),
        }
    }
}

fn reap_adopted(shell: i32) -> io::Result<()> {
    children(|pid| {
        // This walk is advisory: reaping can move the cursor, so each census opens a fresh file.
        if pid != shell && waitable(pid)?.is_some() {
            reap_child(pid)?;
        }
        Ok(())
    })
    .map(|_| ())
}

enum Settlement {
    Waiting,
    Census,
    Empty,
}

fn session_state(shell: i32, signal: i32) -> io::Result<Settlement> {
    let mut leader_seen = false;
    let mut live = false;
    let mut escaped = false;
    let before = children(|pid| {
        leader_seen |= pid == shell;
        if waitable(pid)?.is_none() {
            if pid != shell && cvt(unsafe { libc::getsid(pid) })? != shell {
                escaped = true;
            } else {
                live = true;
                if signal != 0 {
                    cvt(unsafe { libc::kill(pid, signal) })?;
                }
            }
        }
        Ok(())
    })?;
    if !leader_seen {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    // An escaped child may still be the parent of a process in the original session.
    if escaped {
        return Ok(Settlement::Census);
    }
    // Reparenting can only append children while this sole waiter retains every observed PID.
    if live || before != children(|_| Ok(()))? {
        return Ok(Settlement::Waiting);
    }
    Ok(Settlement::Empty)
}

fn children(mut visit: impl FnMut(i32) -> io::Result<()>) -> io::Result<usize> {
    let fd = cvt(unsafe {
        libc::open(
            c"/proc/thread-self/children".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    })?;
    let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
    let out = cvt(unsafe { libc::fstatfs(fd, filesystem.as_mut_ptr()) }).and_then(|_| {
        if unsafe { filesystem.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        read_children(fd, &mut visit)
    });
    unsafe {
        libc::close(fd);
    }
    out
}

fn read_children(fd: RawFd, visit: &mut impl FnMut(i32) -> io::Result<()>) -> io::Result<usize> {
    let mut count = 0;
    let mut pid = 0i32;
    let mut bytes = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        for &byte in &bytes[..n as usize] {
            if byte.is_ascii_digit() {
                pid = pid
                    .checked_mul(10)
                    .and_then(|pid| pid.checked_add(i32::from(byte - b'0')))
                    .ok_or(io::ErrorKind::InvalidData)?;
            } else if byte.is_ascii_whitespace() {
                if pid != 0 {
                    visit(pid)?;
                    count += 1;
                    pid = 0;
                }
            } else {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        if n == 0 {
            if pid != 0 {
                visit(pid)?;
                count += 1;
            }
            return Ok(count);
        }
    }
}

#[cfg(test)]
mod tests;
