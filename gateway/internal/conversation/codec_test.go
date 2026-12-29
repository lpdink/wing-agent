package conversation

import (
	"encoding/json"
	"errors"
	"reflect"
	"testing"
)

func rawRow(t *testing.T, text string) RawRecord {
	t.Helper()
	row, err := ParseRecord([]byte(text))
	if err != nil {
		t.Fatal(err)
	}
	return row
}

func typedRow(t *testing.T, text string) Node {
	t.Helper()
	node, err := DecodeNode(rawRow(t, text))
	if err != nil {
		t.Fatal(err)
	}
	return node
}

func TestDecodeNode(t *testing.T) {
	for _, test := range []struct {
		name, row string
		valid     bool
	}{
		{"empty assistant blocks", `{"role":"assistant","content_blocks":[]}`, true},
		{"flat assistant null", `{"role":"assistant","content":null}`, false},
		{"null user blocks", `{"role":"user","content_blocks":null}`, true},
		{"user blocks", `{"role":"user","content_blocks":[]}`, false},
		{"invalid tool input", `{"role":"assistant","content_blocks":[{"type":"tool_use","id":"c","name":"f","input":[]}]}`, false},
		{"invalid role", `{"role":"other"}`, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			node, err := DecodeNode(rawRow(t, test.row))
			if (err == nil) != test.valid {
				t.Fatalf("DecodeNode = %+v, %v", node, err)
			}
			if test.name == "empty assistant blocks" && node.Message.Blocks == nil {
				t.Fatal("lost authoritative empty blocks")
			}
		})
	}
	if _, err := DecodeNode(rawRow(t, `{"role":"event","type":"future"}`)); !errors.Is(err, ErrUnknownEvent) {
		t.Fatalf("unknown event: %v", err)
	}
}

func TestRecordCanonicalShape(t *testing.T) {
	node := typedRow(t, `{"role":"assistant","uuid":"a","usage":{},"content_blocks":[{"type":"thinking","signature":"","redacted":false},{"type":"tool_use","id":"a","name":"Edit","input":{"z":null,"a":9007199254740993}}]}`)
	row, err := EncodeNode(node, "now")
	if err != nil {
		t.Fatal(err)
	}
	if textField(row, "ts") != "now" || row["content"] != nil {
		t.Fatalf("unexpected record: %s", row)
	}
	var blocks []map[string]json.RawMessage
	if err := json.Unmarshal(row["content_blocks"], &blocks); err != nil {
		t.Fatal(err)
	}
	if string(blocks[0]["signature"]) != `""` || string(blocks[0]["redacted"]) != "false" || string(blocks[1]["input"]) != `{"z":null,"a":9007199254740993}` {
		t.Fatalf("unexpected block shape: %s", row["content_blocks"])
	}
}

func TestChainLeafAndCompactTraversal(t *testing.T) {
	chain := NewChain([]Node{
		typedRow(t, `{"role":"user","uuid":"u"}`),
		typedRow(t, `{"role":"event","type":"done","uuid":"e","parent_uuid":"u"}`),
		typedRow(t, `{"role":"user","uuid":"c","unzip_last_uuid":"e"}`),
		typedRow(t, `{"role":"assistant","uuid":"a","parent_uuid":"c"}`),
		typedRow(t, `{"role":"user","uuid":"c","unzip_last_uuid":"e","content":"updated"}`),
	})
	if chain.Tip() != "a" || len(chain.Active()) != 2 || len(chain.Window()) != 2 {
		t.Fatalf("tip=%q active=%v window=%v", chain.Tip(), chain.Active(), chain.Window())
	}
	var got []string
	for _, node := range chain.RetainedHistory() {
		id, _, _ := node.links()
		got = append(got, id)
	}
	if !reflect.DeepEqual(got, []string{"u", "e", "c", "a"}) || *chain.Window()[0].Content != "updated" {
		t.Fatalf("full chain = %v", got)
	}
}

func TestSystemCompose(t *testing.T) {
	for _, test := range []struct {
		prompt SystemPrompt
		want   string
	}{
		{SystemPrompt{}, ""},
		{SystemPrompt{Base: "base", Append: "  restored\n", Rules: "rules", Skills: "skills"}, "base\n\n  restored\n\n\nrules\n\nskills"},
		{SystemPrompt{Base: "base", Skills: "skills"}, "base\n\nskills"},
	} {
		got := test.prompt.Compose()
		if got.Role != RoleSystem || got.Content == nil || *got.Content != test.want {
			t.Fatalf("Compose(%+v) = %+v", test.prompt, got)
		}
	}
	if got := AppendSystemPrompt(" saved ", "\x1c new\ntext\r\n"); got != " saved \nnew\ntext" {
		t.Fatalf("append = %q", got)
	}
}
