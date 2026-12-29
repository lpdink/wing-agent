package session

import (
	"context"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// promptTools travels with exactly one queued input. It never enters the session binding,
// which also supplies fork, compaction, session snapshots and stored metadata.
type promptTools struct {
	lifetime             context.Context
	sessionID, requestID string
	tools                tools.Snapshot
	declarations         []conversation.ToolDeclaration
}

func (in *Input) SetScopedTools(lifetime context.Context, sessionID string, bindings []tools.Binding) error {
	snapshot, err := tools.Bind(bindings)
	if err != nil {
		return invalidf("invalid scoped_tools: %s", err)
	}
	declarations, err := projectToolDeclarations(snapshot, nil)
	if err != nil {
		return err
	}
	in.scope = &promptTools{
		lifetime: lifetime, sessionID: sessionID, requestID: in.RequestID,
		tools: snapshot, declarations: declarations,
	}
	return nil
}

func (p *promptTools) admit(m *managedSession, in Input) error {
	if m == nil || m.id != p.sessionID || in.RequestID != p.requestID || in.Directed || in.OriginProvided || in.Sender != conversation.SenderUser {
		return invalidf("scoped_tools requires a direct prompt for the exact session")
	}
	if m.binding.pendingPublication != nil {
		return invalidf("scoped_tools unavailable while session tool permissions are unconfirmed")
	}
	if !m.service.options.Tools.AllowsScopedTools(m.binding.tools) {
		return invalidf("scoped_tools disabled for restricted templates")
	}
	return p.apply(m, &Execution{Tools: m.binding.tools, Declarations: m.binding.declarations.Tools()})
}

func (p *promptTools) apply(m *managedSession, execution *Execution) error {
	if p.lifetime.Err() != nil {
		return invalidf("scoped_tools host disconnected")
	}
	if m.metadata.Tools != nil {
		return invalidf("scoped_tools disabled by an explicit tools list")
	}
	combined, err := execution.Tools.WithScopedTools(p.tools)
	if err != nil {
		return invalidf("scoped_tools conflicts with session tools")
	}
	for _, frozen := range execution.Declarations {
		for _, added := range p.declarations {
			if frozen.Name == added.Name {
				return invalidf("scoped_tools conflicts with session declarations")
			}
		}
	}
	execution.Tools = combined
	execution.Declarations = append(execution.Declarations, p.declarations...)
	return nil
}

func (t *Turn) scopedTools() *promptTools {
	if len(t.inputs) == 0 {
		return nil
	}
	return t.inputs[0].scope
}
