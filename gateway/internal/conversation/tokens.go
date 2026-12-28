package conversation

import (
	"math"
	"math/big"
	"strings"
	"unicode"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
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

func (chain *Chain) ContextStats() ContextStats {
	return chain.contextStats(nil)
}

func (chain *Chain) contextStats(next *Message) ContextStats {
	var result ContextStats
	var positions map[string]int
	var dangling *Message
	var anchor UsageAnchor
	trustStart, anchorPosition := 0, -1
	for i, node := range chain.active {
		message := node.Message
		if message == nil {
			continue
		}
		if message.UsageBoundaryUUID != "" || message.emptyBoundary {
			if positions == nil {
				positions = make(map[string]int, len(chain.active))
				for j, active := range chain.active {
					id, _, _ := active.links()
					positions[id] = j
				}
			}
			if position, ok := positions[message.UsageBoundaryUUID]; ok {
				trustStart, dangling = max(trustStart, position+1), nil
			} else {
				dangling = message
			}
		}
		if message.Role == RoleAssistant && message.Usage != nil && message.Usage.PromptTokens > 0 {
			anchor = UsageAnchor{MessageIndex: result.MessageCount, PromptTokens: message.Usage.PromptTokens}
			anchorPosition = i
		}
		result.MessageCount++
	}
	if next != nil {
		result.MessageCount++
	}
	// A later declaration can invalidate any anchor seen so far.
	if dangling != nil {
		result.DanglingBoundary = new(dangling.UsageBoundaryUUID)
	} else if anchorPosition >= trustStart {
		result.Anchor, result.Tokens = new(anchor), anchor.PromptTokens
		return result
	}
	for _, node := range chain.active {
		if node.Message != nil {
			result.Tokens = addTokens(result.Tokens, EstimateMessageTokens(*node.Message))
		}
	}
	if next != nil {
		result.Tokens = addTokens(result.Tokens, EstimateMessageTokens(*next))
	}
	return result
}

// Count the established message framing directly. Escapes count as ASCII,
// including the delimiters around quoted text and tool calls.
func EstimateMessageTokens(message Message) int64 {
	var cost tokenCost
	cost.other = int64(len("Message()"))
	cost.add(string(message.Role))
	if message.ToolCallID != "" {
		cost.other += int64(len(" tool_call_id="))
		cost.add(message.ToolCallID)
	}
	if thinking := message.Reasoning(); thinking != "" {
		cost.other += int64(len(" reasoning="))
		cost.quoted(thinking)
	}
	if text := message.Text(); text != "" {
		cost.other += int64(len(" content="))
		cost.quoted(text)
	}
	if calls := message.ToolCalls(); len(calls) != 0 {
		cost.other += int64(len(" tool_calls=[]") + (len(calls)-1)*len(", "))
		for _, call := range calls {
			args, err := wirejson.Prompt(toolArguments(call.Arguments))
			if err != nil {
				args = string(call.Arguments)
			}
			cost.add(call.Name)
			cost.other += 2
			cost.add(args)
		}
	}
	// Rounding each weight before addition keeps the compaction boundary stable.
	total := int64(float64(float64(cost.cjk)*0.7) + float64(float64(cost.other)*0.3))
	for _, ref := range message.Media {
		total = addTokens(total, estimateImageTokens(ref))
	}
	return total
}

type tokenCost struct{ cjk, other int64 }

func (c *tokenCost) add(text string) {
	for _, char := range text {
		c.count(char)
	}
}

func (c *tokenCost) count(char rune) {
	if (char >= 0x4e00 && char <= 0x9fff) || (char >= 0x3400 && char <= 0x4dbf) ||
		(char >= 0xf900 && char <= 0xfaff) || (char >= 0x2e80 && char <= 0x2eff) {
		c.cjk++
	} else {
		c.other++
	}
}

func (c *tokenCost) quoted(text string) {
	quote := '\''
	if strings.ContainsRune(text, '\'') && !strings.ContainsRune(text, '"') {
		quote = '"'
	}
	c.other += 2
	for _, char := range text {
		switch {
		case char == quote || char == '\\' || char == '\n' || char == '\r' || char == '\t':
			c.other += 2
		case unicode.IsPrint(char):
			c.count(char)
		case char < 0x100:
			c.other += 4
		case char < 0x10000:
			c.other += 6
		default:
			c.other += 10
		}
	}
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
