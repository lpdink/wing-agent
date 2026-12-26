//go:build !darwin

package provider

func systemProxySettings() (map[string]string, error) { return nil, nil }
