package session

import "context"

type compactOperation struct {
	cancel context.CancelFunc
	done   chan struct{}
}
