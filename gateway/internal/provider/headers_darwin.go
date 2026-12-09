package provider

import "syscall"

func platformRelease() string {
	release, _ := syscall.Sysctl("kern.osrelease")
	return release
}
