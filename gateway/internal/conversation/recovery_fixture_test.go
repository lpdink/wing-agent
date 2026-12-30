package conversation

import (
	"fmt"
	"io"
	"strings"
)

type recoveryFixtureInfo struct {
	totalBytes     int64
	oldRows        int
	tailRows       int
	tailBytes      int64
	summaryOffset  int64
	summaryBytes   int64
	activeMessages int
}

type fixtureRow struct {
	kind   int
	uuid   string
	parent string
	id     string
	line   func(content int) string
}

const (
	rowUser = iota
	rowAssistantText
	rowAssistantCall
	rowToolResult
	rowEventDone
	rowEventResult
)

func fixtureRowKinds(index, total int, lastIsResult bool) int {
	if lastIsResult && index == total-1 {
		return rowEventResult
	}
	return index % 6
}

func makeFixtureRow(kind int, uuid, parent, callID string) fixtureRow {
	row := fixtureRow{kind: kind, uuid: uuid, parent: parent, id: callID}
	parentField := ""
	if parent != "" {
		parentField = `,"parent_uuid":"` + parent + `"`
	}
	switch kind {
	case rowUser:
		row.line = func(content int) string {
			return `{"role":"user","uuid":"` + uuid + `"` + parentField + `,"content":"` + strings.Repeat("u", content) + `"}`
		}
	case rowAssistantText:
		row.line = func(content int) string {
			return `{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + strings.Repeat("a", content) + `"}]}`
		}
	case rowAssistantCall:
		row.line = func(content int) string {
			return `{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + strings.Repeat("c", content) +
				`"},{"type":"tool_use","id":"` + callID + `","name":"Read","input":{}}]}`
		}
	case rowToolResult:
		row.line = func(content int) string {
			return `{"role":"tool","uuid":"` + uuid + `"` + parentField + `,"tool_call_id":"` + callID + `","tool_success":true,"content":"` + strings.Repeat("t", content) + `"}`
		}
	case rowEventDone:
		row.line = func(int) string {
			return `{"role":"event","type":"done","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`
		}
	case rowEventResult:
		row.line = func(int) string {
			return `{"role":"event","type":"turn_result","subtype":"success","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`
		}
	}
	return row
}

func buildFixtureSegment(prefix string, count int, target int64, parent string, lastIsResult bool) ([]fixtureRow, []int, int64) {
	rows := make([]fixtureRow, count)
	var messageRows []int
	for i := range count {
		kind := fixtureRowKinds(i, count, lastIsResult)
		uuid := fmt.Sprintf("%s-%06d", prefix, i)
		callID := ""
		if kind == rowAssistantCall {
			callID = fmt.Sprintf("%s-call-%06d", prefix, i)
		} else if kind == rowToolResult && i > 0 {
			callID = fmt.Sprintf("%s-call-%06d", prefix, i-1)
		}
		rows[i] = makeFixtureRow(kind, uuid, parent, callID)
		parent = uuid
		if kind != rowEventDone && kind != rowEventResult {
			messageRows = append(messageRows, i)
		}
	}
	var skeleton int64
	for _, row := range rows {
		skeleton += int64(len(row.line(0)) + 1)
	}
	remaining := target - skeleton
	contents := make([]int, count)
	if len(messageRows) > 0 {
		base := int(remaining) / len(messageRows)
		extra := int(remaining) % len(messageRows)
		for n, index := range messageRows {
			contents[index] = base
			if n < extra {
				contents[index]++
			}
		}
	}
	// Recompute exact bytes from the assigned lengths for callers.
	var size int64
	for i, row := range rows {
		size += int64(len(row.line(contents[i])) + 1)
	}
	return rows, contents, size
}

func writeRecoveryFixture(w io.Writer, oldRows int, oldTarget, tailTarget int64) (recoveryFixtureInfo, error) {
	if oldRows <= 0 || oldRows%6 != 0 {
		oldRows = ((oldRows + 5) / 6) * 6
	}
	tailRows := int(tailTarget / 1700)
	if tailRows < 6 {
		tailRows = 6
	}
	tailRows = ((tailRows + 5) / 6) * 6
	old, oldContents, oldSize := buildFixtureSegment("old", oldRows, oldTarget, "", true)
	oldLastMessage := ""
	for _, row := range old {
		if row.kind != rowEventDone && row.kind != rowEventResult {
			oldLastMessage = row.uuid
		}
	}
	summary := `{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"` + oldLastMessage + `","content":"[Compact] prior history"}`
	tail, tailContents, tailSize := buildFixtureSegment("tail", tailRows, tailTarget, "summary", true)
	var info recoveryFixtureInfo
	info.oldRows = oldRows
	info.tailRows = tailRows
	info.tailBytes = tailSize
	activeMessages := 1
	for _, row := range tail {
		if row.kind != rowEventDone && row.kind != rowEventResult {
			activeMessages++
		}
	}
	info.activeMessages = activeMessages
	write := func(data string) error {
		n, err := io.WriteString(w, data)
		info.totalBytes += int64(n)
		return err
	}
	for i, row := range old {
		if err := write(row.line(oldContents[i]) + "\n"); err != nil {
			return info, err
		}
	}
	info.summaryOffset = info.totalBytes
	if err := write(summary + "\n"); err != nil {
		return info, err
	}
	info.summaryBytes = int64(len(summary) + 1)
	for i, row := range tail {
		if err := write(row.line(tailContents[i]) + "\n"); err != nil {
			return info, err
		}
	}
	_ = oldSize
	return info, nil
}
