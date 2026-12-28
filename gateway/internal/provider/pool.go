package provider

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"time"
)

// Pool shares connections by provider name. Replacement preserves active
// leases until the complete calls, including any retries, have returned.
type Pool struct {
	mu       sync.Mutex
	current  map[string]*poolEntry
	draining map[*poolEntry]string
	closed   bool
}

type poolEntry struct {
	client  *Min
	active  int
	visible bool
}

func NewPool(configs []Config) (*Pool, error) {
	entries, err := buildEntries(configs)
	if err != nil {
		return nil, err
	}
	return &Pool{current: entries, draining: make(map[*poolEntry]string)}, nil
}

func buildEntries(configs []Config) (map[string]*poolEntry, error) {
	entries := make(map[string]*poolEntry, len(configs))
	for _, config := range configs {
		if _, exists := entries[config.Name]; exists || config.Name == "" {
			closeEntries(entries)
			return nil, fmt.Errorf("duplicate or empty provider name %q", config.Name)
		}
		client, err := New(config)
		if err != nil {
			closeEntries(entries)
			return nil, fmt.Errorf("provider %q: %w", config.Name, err)
		}
		entries[config.Name] = &poolEntry{client: client}
	}
	return entries, nil
}

func closeEntries(entries map[string]*poolEntry) {
	for _, entry := range entries {
		entry.client.Close()
	}
}

// Reset validates and builds all configurations before making any visible.
// A removed name remains usable if its client was already in use or built by
// a previous reset. The settings layer controls which new sessions can bind it.
func (p *Pool) Reset(configs []Config) (int, error) {
	return p.replace(configs, true)
}

// Initialize installs startup clients before any session has resolved them.
// Generate or Bind makes a startup client visible as it is first used.
func (p *Pool) Initialize(configs []Config) (int, error) {
	return p.replace(configs, false)
}

func (p *Pool) replace(configs []Config, visible bool) (int, error) {
	fresh, err := buildEntries(configs)
	if err != nil {
		return 0, err
	}
	p.mu.Lock()
	if p.closed {
		p.mu.Unlock()
		closeEntries(fresh)
		return 0, ErrClosed
	}
	var retired []*poolEntry
	for name, entry := range p.current {
		if _, present := fresh[name]; !present && entry.visible {
			continue
		}
		delete(p.current, name)
		if entry.active > 0 {
			p.draining[entry] = name
		} else {
			retired = append(retired, entry)
		}
	}
	for name, entry := range fresh {
		entry.visible = visible
		p.current[name] = entry
	}
	p.mu.Unlock()
	for _, entry := range retired {
		entry.client.Close()
	}
	return len(fresh), nil
}

// Bind records that a session has resolved a provider name, including before
// its first model call. Call it when accepting a new session or model binding.
func (p *Pool) Bind(name string) error {
	p.mu.Lock()
	defer p.mu.Unlock()
	_, err := p.resolveLocked(name)
	return err
}

func (p *Pool) resolveLocked(name string) (*poolEntry, error) {
	if p.closed {
		return nil, ErrClosed
	}
	entry := p.current[name]
	if entry == nil {
		return nil, fmt.Errorf("unknown provider %q", name)
	}
	entry.visible = true
	return entry, nil
}

// Options contains the read-only defaults from an existing provider instance.
type Options struct {
	APIURL          string
	Thinking        bool
	ReasoningEffort string
}

// Peek reads the current instance's defaults without binding a provider name.
func (p *Pool) Peek(name string) (Options, bool) {
	p.mu.Lock()
	entry := p.current[name]
	present := entry != nil && entry.visible
	p.mu.Unlock()
	if !present {
		return Options{}, false
	}
	client := entry.client
	return Options{
		APIURL:          strings.TrimRight(client.config.BaseURL, "/"),
		Thinking:        ConfiguredThinking(client.config.Protocol, client.extra),
		ReasoningEffort: client.config.ReasoningEffort,
	}, true
}

// RetryLimits reads the current client's budget without taking a lease.
// Startup clients can serve requests before they are visible to Peek and Inflight.
func (p *Pool) RetryLimits(name string) (int, time.Duration, bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	entry := p.current[name]
	if entry == nil {
		return 0, 0, false
	}
	return entry.client.config.MaxRetries, entry.client.config.MaxRetryDelay, true
}

// Generate acquires and registers the lease atomically against Reset and Close.
func (p *Pool) Generate(ctx context.Context, name string, call Call, emit func(Frame)) (Result, error) {
	p.mu.Lock()
	entry, err := p.resolveLocked(name)
	if err != nil {
		p.mu.Unlock()
		if err == ErrClosed && emit != nil {
			emit(Frame{Attempt: 1, Retry: &Retry{Stage: "transport", Attempt: 1, Exhausted: true, Err: ErrClosed}})
		}
		return Result{}, err
	}
	entry.active++
	p.mu.Unlock()
	defer p.release(entry)
	return entry.client.Generate(ctx, call, emit)
}

func (p *Pool) release(entry *poolEntry) {
	p.mu.Lock()
	entry.active--
	_, draining := p.draining[entry]
	closeEntry := draining && entry.active == 0
	if closeEntry {
		delete(p.draining, entry)
	}
	p.mu.Unlock()
	if closeEntry {
		entry.client.Close()
	}
}

// Inflight sums current and draining leases by provider name.
func (p *Pool) Inflight() map[string]int {
	p.mu.Lock()
	defer p.mu.Unlock()
	counts := make(map[string]int)
	for name, entry := range p.current {
		if entry.visible {
			counts[name] = entry.active
		}
	}
	for entry, name := range p.draining {
		counts[name] += entry.active
	}
	return counts
}

// Close cancels all current and draining calls and releases idle connections.
func (p *Pool) Close() {
	p.mu.Lock()
	current, draining := p.current, p.draining
	p.closed, p.current, p.draining = true, nil, nil
	p.mu.Unlock()
	closeEntries(current)
	for entry := range draining {
		entry.client.Close()
	}
}
