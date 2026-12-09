//go:build !wing_probe_coverage || !unix

// Package probecov integrates instrumented gateway builds with probe teardown.
package probecov

// Start returns a flush function for graceful shutdown.
func Start() func() {
	return func() {}
}
