package conversation

import (
	"fmt"
	"math"
	"math/big"
	"strings"
	"unicode"
)

// UsageAnchor measures the messages strictly before MessageIndex.
type UsageAnchor struct {
	MessageIndex int
	PromptTokens int64
}

type ContextStats struct {
	MessageCount int
	Tokens       int64
	Anchor       *UsageAnchor
	// DanglingBoundary identifies the last declaration when it cannot resolve.
	// Session may use it to log once before falling back to estimation.
	DanglingBoundary *string
}

func (chain *Chain) contextUsage() (*UsageAnchor, *string) {
	positions := make(map[string]int, len(chain.active))
	for i, node := range chain.active {
		id, _, _ := node.links()
		positions[id] = i
	}
	trustStart := 0
	var dangling *string
	for _, node := range chain.active {
		message := node.Message
		if message == nil || (message.UsageBoundaryUUID == "" && !message.emptyBoundary) {
			continue
		}
		if position, ok := positions[message.UsageBoundaryUUID]; ok {
			trustStart, dangling = max(trustStart, position+1), nil
		} else {
			boundary := message.UsageBoundaryUUID
			dangling = &boundary
		}
	}
	if dangling != nil {
		return nil, dangling
	}
	var anchor *UsageAnchor
	index := 0
	for i, node := range chain.active {
		if message := node.Message; message != nil {
			if i >= trustStart && message.Role == RoleAssistant && message.Usage != nil && message.Usage.PromptTokens > 0 {
				anchor = &UsageAnchor{MessageIndex: index, PromptTokens: message.Usage.PromptTokens}
			}
			index++
		}
	}
	return anchor, nil
}

func (chain *Chain) ContextStats() ContextStats {
	return chain.contextStats(chain.Window(), nil)
}

func (chain *Chain) contextStats(window []Message, next *Message) ContextStats {
	anchor, dangling := chain.contextUsage()
	result := ContextStats{MessageCount: len(window), Anchor: anchor, DanglingBoundary: dangling}
	if next != nil {
		result.MessageCount++
	}
	if anchor != nil {
		result.Tokens = anchor.PromptTokens
		return result
	}
	for _, message := range window {
		result.Tokens = addTokens(result.Tokens, EstimateMessageTokens(message))
	}
	if next != nil {
		result.Tokens = addTokens(result.Tokens, EstimateMessageTokens(*next))
	}
	return result
}

func EstimateMessageTokens(message Message) int64 {
	var repr strings.Builder
	repr.WriteString("Message(")
	repr.WriteString(string(message.Role))
	if message.ToolCallID != "" {
		repr.WriteString(" tool_call_id=")
		repr.WriteString(message.ToolCallID)
	}
	if thinking := message.Reasoning(); thinking != "" {
		repr.WriteString(" reasoning=")
		writePythonRepr(&repr, thinking)
	}
	if text := message.Text(); text != "" {
		repr.WriteString(" content=")
		writePythonRepr(&repr, text)
	}
	if calls := message.ToolCalls(); len(calls) != 0 {
		repr.WriteString(" tool_calls=[")
		for i, call := range calls {
			if i > 0 {
				repr.WriteString(", ")
			}
			args, err := spacedJSON(toolArguments(call.Arguments))
			if err != nil {
				args = string(call.Arguments)
			}
			repr.WriteString(call.Name)
			repr.WriteByte('(')
			repr.WriteString(args)
			repr.WriteByte(')')
		}
		repr.WriteByte(']')
	}
	repr.WriteByte(')')
	var cjk, other int64
	for _, char := range repr.String() {
		if (char >= 0x4e00 && char <= 0x9fff) || (char >= 0x3400 && char <= 0x4dbf) ||
			(char >= 0xf900 && char <= 0xfaff) || (char >= 0x2e80 && char <= 0x2eff) {
			cjk++
		} else {
			other++
		}
	}
	// The two rounded Python float products must remain separate from addition.
	total := int64(float64(float64(cjk)*0.7) + float64(float64(other)*0.3))
	for _, ref := range message.Media {
		total = addTokens(total, estimateImageTokens(ref))
	}
	return total
}

func writePythonRepr(out *strings.Builder, text string) {
	quote := '\''
	if strings.ContainsRune(text, '\'') && !strings.ContainsRune(text, '"') {
		quote = '"'
	}
	out.WriteRune(quote)
	for _, char := range text {
		switch {
		case char == quote || char == '\\':
			out.WriteByte('\\')
			out.WriteRune(char)
		case char == '\n':
			out.WriteString(`\n`)
		case char == '\r':
			out.WriteString(`\r`)
		case char == '\t':
			out.WriteString(`\t`)
		case unicode.IsPrint(char):
			out.WriteRune(char)
		case char < 0x100:
			fmt.Fprintf(out, `\x%02x`, char)
		case char < 0x10000:
			fmt.Fprintf(out, `\u%04x`, char)
		default:
			fmt.Fprintf(out, `\U%08x`, char)
		}
	}
	out.WriteRune(quote)
}

func estimateImageTokens(ref MediaRef) int64 {
	const maxSafeDimension = math.MaxUint32
	if ref.Width >= 0 && ref.Height >= 0 && ref.Width <= maxSafeDimension && ref.Height <= maxSafeDimension {
		return int64((uint64(ref.Width)*uint64(ref.Height) + 749) / 750)
	}
	var pixels big.Int
	pixels.Mul(big.NewInt(ref.Width), big.NewInt(ref.Height))
	pixels.Add(&pixels, big.NewInt(749))
	pixels.Div(&pixels, big.NewInt(750))
	if pixels.IsInt64() {
		return pixels.Int64()
	}
	if pixels.Sign() < 0 {
		return math.MinInt64
	}
	return math.MaxInt64
}

func addTokens(left, right int64) int64 {
	if right > 0 && left > math.MaxInt64-right {
		return math.MaxInt64
	}
	if right < 0 && left < math.MinInt64-right {
		return math.MinInt64
	}
	return left + right
}
