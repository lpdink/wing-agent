package main

import (
	"net"
	"os"
	"path/filepath"
	"strconv"
	"testing"
)

func TestCoverageCommandExitCodes(t *testing.T) {
	root := t.TempDir()
	t.Setenv("WING_HOME", filepath.Join(root, "wing"))
	t.Setenv("WING_SESSIONS_PATH", filepath.Join(root, "sessions"))
	for _, test := range []struct {
		name string
		args []string
		code int
	}{
		{"help", []string{"--help"}, 0},
		{"invalid port", []string{"--port", "not-a-number"}, 2},
		{"positional argument", []string{"unexpected"}, 2},
	} {
		t.Run(test.name, func(t *testing.T) {
			if code, sig := run(test.args); code != test.code || sig != nil {
				t.Fatalf("run %v = %d, %v, want %d, nil", test.args, code, sig, test.code)
			}
		})
	}
	if _, err := os.Stat(filepath.Join(root, "wing")); !os.IsNotExist(err) {
		t.Fatalf("argument validation touched the configured home: %v", err)
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	port := strconv.Itoa(listener.Addr().(*net.TCPAddr).Port)
	if code, sig := run([]string{"-H", "127.0.0.1", "-p", port}); code != 1 || sig != nil {
		t.Fatalf("address conflict = %d, %v, want 1, nil", code, sig)
	}
	if code, sig := run([]string{"--host", "127.0.0.1", "--port", port}); code != 1 || sig != nil {
		t.Fatalf("second startup = %d, %v, want clean startup followed by another address conflict", code, sig)
	}
	blocked := filepath.Join(root, "blocked")
	if err := os.WriteFile(blocked, []byte("plain file"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("WING_HOME", blocked)
	if code, sig := run(nil); code != 1 || sig != nil {
		t.Fatalf("invalid home = %d, %v, want 1, nil", code, sig)
	}
}
