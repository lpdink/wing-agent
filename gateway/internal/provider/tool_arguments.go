package provider

import (
	"encoding/json"
	"encoding/json/jsontext"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const toolUnicodeError = "Tool call arguments must be valid UTF-8. Replace lone surrogate characters."

// argumentText retains invalid Unicode that encoding/json replaces while
// decoding the outer JSON string around a tool argument fragment.
type argumentText struct {
	text        string
	invalidUTF8 bool
}

func (a *argumentText) UnmarshalJSON(raw []byte) error {
	*a = argumentText{invalidUTF8: !jsontext.Value(raw).IsValid()}
	return json.Unmarshal(raw, &a.text)
}

func (c *pendingCall) appendArgs(fragment argumentText) {
	c.args.WriteString(fragment.text)
	c.invalidUTF8 = c.invalidUTF8 || fragment.invalidUTF8
}

func (c *pendingCall) finalize() conversation.Block {
	return finalizedToolText(c.id, c.name, argumentText{c.args.String(), c.invalidUTF8})
}

func finalizedToolText(id, name string, raw argumentText) conversation.Block {
	block := finalizedTool(id, name, raw.text)
	if block.InputError == nil && raw.invalidUTF8 {
		block.Input = json.RawMessage(`{}`)
		message := toolUnicodeError
		block.InputError = &message
	}
	return block
}
