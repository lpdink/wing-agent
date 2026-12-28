package provider

import "syscall"

func platformRelease() string {
	var info syscall.Utsname
	if syscall.Uname(&info) != nil {
		return ""
	}
	var release []byte
	for _, c := range info.Release {
		if c == 0 {
			break
		}
		release = append(release, byte(c))
	}
	return string(release)
}
