package process

import "syscall"

// waitExited observes the exit without releasing the PID to the kernel.
func waitExited(pid int) error {
	// Synchronize creation and close-on-exec with os/exec's fork.
	syscall.ForkLock.RLock()
	kq, err := syscall.Kqueue()
	if err == nil {
		syscall.CloseOnExec(kq)
	}
	syscall.ForkLock.RUnlock()
	if err != nil {
		return err
	}
	defer syscall.Close(kq)

	var event syscall.Kevent_t
	syscall.SetKevent(&event, pid, syscall.EVFILT_PROC, syscall.EV_ADD|syscall.EV_ONESHOT)
	event.Fflags = syscall.NOTE_EXIT
	for {
		_, err = syscall.Kevent(kq, []syscall.Kevent_t{event}, nil, nil)
		if err != syscall.EINTR {
			break
		}
	}
	if err == syscall.ESRCH {
		return nil
	} // Already exited before registration.
	if err != nil {
		return err
	}
	for {
		_, err = syscall.Kevent(kq, nil, []syscall.Kevent_t{event}, nil)
		if err != syscall.EINTR {
			return err
		}
	}
}
