package provider

import (
	"fmt"
	"net/http"
	"runtime"
)

func setUserAgent(headers http.Header, preset string) error {
	arch := runtime.GOARCH
	switch arch {
	case "amd64":
		arch = "x86_64"
	case "arm64":
		if runtime.GOOS == "linux" {
			arch = "aarch64"
		}
	}
	switch preset {
	case "opencode":
		headers.Set("User-Agent", fmt.Sprintf("opencode/1.3.17 (%s %s; %s)", runtime.GOOS, platformRelease(), arch))
	case "qwen-code":
		ua := fmt.Sprintf("QwenCode/0.14.3 (%s; %s)", runtime.GOOS, arch)
		headers.Set("User-Agent", ua)
		headers.Set("X-DashScope-CacheControl", "enable")
		headers.Set("X-DashScope-UserAgent", ua)
		headers.Set("X-DashScope-AuthType", "qwen-oauth")
	default:
		return fmt.Errorf("unknown user_agent preset %q", preset)
	}
	return nil
}
