package conversation

import "slices"

// Chain indexes a confirmed history prefix. Session owns mutations. Returned
// nodes and their nested message and event values are read-only snapshots.
type Chain struct {
	indexed  map[string]Node
	shadowed map[string]int  // Decodable occurrences before each winning UUID, including filtered results.
	retired  map[string]bool // Before the projected window, true for a message and false for an event.
	active   []Node
	tip      string
}

// NewChain restores the last leaf in physical append order. Duplicate IDs
// resolve to the last readable node. Missing parents stop traversal.
func NewChain(nodes []Node) *Chain {
	chain := &Chain{indexed: make(map[string]Node, len(nodes))}
	parents := make(map[string]bool)
	for _, node := range nodes {
		id, parent, _ := node.links()
		if id != "" {
			if _, duplicate := chain.indexed[id]; duplicate {
				chain.countEarlier(id, 1)
			}
			chain.indexed[id] = node
			parents[parent] = true
			chain.tip = id
		}
	}
	for index := len(nodes) - 1; index >= 0; index-- {
		id, _, _ := nodes[index].links()
		if id != "" && !parents[id] {
			chain.tip = id
			break
		}
	}
	chain.active = chain.walk(chain.tip, false)
	return chain
}

func (chain *Chain) countEarlier(id string, n int) {
	if chain.shadowed == nil {
		chain.shadowed = make(map[string]int)
	}
	chain.shadowed[id] += n
}

func (node Node) links() (uuid, parent, unzip string) {
	if node.Message != nil {
		return node.Message.UUID, node.Message.ParentUUID, node.Message.UnzipLastUUID
	}
	if node.Event != nil {
		return node.Event.UUID, node.Event.ParentUUID, node.Event.UnzipLastUUID
	}
	return "", "", ""
}

func (node Node) hasParentField() bool {
	_, parent, _ := node.links()
	return parent != "" || (node.Message != nil && node.Message.emptyParent) || (node.Event != nil && node.Event.emptyParent)
}

func (node Node) predecessor(acrossCompact bool) string {
	_, parent, unzip := node.links()
	if acrossCompact && !node.hasParentField() {
		return unzip
	}
	return parent
}

func (chain *Chain) walk(tip string, acrossCompact bool) []Node {
	result := make([]Node, 0)
	seen := make(map[string]bool)
	for tip != "" && !seen[tip] {
		node, ok := chain.indexed[tip]
		if !ok {
			break
		}
		seen[tip] = true
		result = append(result, node)
		tip = node.predecessor(acrossCompact)
	}
	slices.Reverse(result)
	return result
}

func (chain *Chain) Tip() string { return chain.tip }

// HasUUID also covers recorded IDs outside a restored window.
func (chain *Chain) HasUUID(uuid string) bool {
	_, indexed := chain.indexed[uuid]
	_, retired := chain.retired[uuid]
	return indexed || retired
}

func (chain *Chain) Find(uuid string) (Node, bool) {
	node, ok := chain.indexed[uuid]
	return node, ok
}

func (chain *Chain) Active() []Node { return slices.Clone(chain.active) }

// RetainedHistory follows unzip links through the retained nodes. Use HistoryDecoder on
// the durable log for the complete history of a projected session.
func (chain *Chain) RetainedHistory() []Node { return chain.walk(chain.tip, true) }

// Window projects the active chain to model messages in chain order.
func (chain *Chain) Window() []Message {
	messages := make([]Message, 0, len(chain.active))
	for _, node := range chain.active {
		if node.Message != nil {
			messages = append(messages, *node.Message)
		}
	}
	return messages
}
