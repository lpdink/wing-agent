//go:build !darwin && !linux

package provider

func platformRelease() string { return "" }
