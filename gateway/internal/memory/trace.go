package memory

import (
	"context"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log/slog"
	"maps"
	"os"
	"path/filepath"
	"slices"
)

const traceDiscovery = 16

type historyScan struct {
	dir           *os.File
	seen, covered string
	pending       bool
}

type traceWork struct {
	reader     *traceReader
	cursor     traceCursor
	projection projection
	batch      *traceBatch
}

type traceIssue struct {
	key string
	err error
}

type Indexer struct {
	store            *Store
	root             string
	open             OpenHistory
	log              *slog.Logger
	coverage         func(field string, ratio float64)
	scans            [2]historyScan
	cursorAfter      string
	workAfter        string
	recheckAfter     string
	waiting          []string
	working          map[string]*traceWork
	missing          map[string]bool
	issues           map[string]traceIssue
	partial, damaged map[string]string
	scanError        string
}

// NewIndexer uses the existing gateway job loop. Step and Close run on that
// loop's owning goroutine, with no asynchronous storage writes left behind.
func NewIndexer(store *Store, root string, open OpenHistory, logger *slog.Logger, coverage func(string, float64)) (*Indexer, error) {
	root, err := historyRoot(root)
	if err != nil {
		return nil, err
	}
	index := &Indexer{store: store, root: root, open: open, log: logger, coverage: coverage,
		working: make(map[string]*traceWork), missing: make(map[string]bool), issues: make(map[string]traceIssue),
		partial: make(map[string]string), damaged: make(map[string]string)}
	store.SetHistoryIndex(true)
	return index, nil
}

func (i *Indexer) Close() error {
	var err error
	for _, scan := range i.scans {
		if scan.dir != nil {
			err = errors.Join(err, scan.dir.Close())
		}
	}
	for _, work := range i.working {
		err = errors.Join(err, work.reader.close())
	}
	return err
}

func (i *Indexer) Step(ctx context.Context) error {
	var faults error
	budget := 256 * 1024
	visited := make(map[string]bool)
	active := slices.Sorted(maps.Keys(i.working))
	for _, id := range afterID(active, i.workAfter) {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		visited[id] = true
		before := budget
		i.visit(ctx, id, &budget)
		if budget < before {
			i.workAfter = id
		}
	}
	for pos, path := range []string{i.root, filepath.Join(i.root, ".archive")} {
		ids, err := i.scans[pos].discover(path)
		faults = errors.Join(faults, err)
		i.enqueue(ids, visited)
	}
	ids, err := i.store.traceCursorIDs(ctx, i.root, i.cursorAfter, traceDiscovery)
	faults = errors.Join(faults, err)
	if err == nil {
		i.cursorAfter = ""
		if len(ids) == traceDiscovery {
			i.cursorAfter = ids[len(ids)-1]
		}
		i.enqueue(ids, visited)
	}
	recheck := i.recheckIDs()
	i.enqueue(recheck, visited)
	pending := i.waiting
	i.waiting = nil
	for ordinal, id := range pending {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if ordinal >= 4*traceDiscovery || budget <= 0 || !visited[id] && !i.visit(ctx, id, &budget) {
			i.waiting = append(i.waiting, id)
		}
	}
	paused, counts, err := i.store.traceDiagnostics(ctx, i.root)
	faults = errors.Join(faults, err)
	i.publish(paused, counts, faults)
	return faults
}

func afterID(ids []string, after string) []string {
	pivot, found := slices.BinarySearch(ids, after)
	if found {
		pivot++
	}
	return append(slices.Clone(ids[pivot:]), ids[:pivot]...)
}

func (i *Indexer) recheckIDs() []string {
	ids := slices.AppendSeq(slices.Collect(maps.Keys(i.issues)), maps.Keys(i.partial))
	ids = slices.AppendSeq(ids, maps.Keys(i.damaged))
	slices.Sort(ids)
	ids = afterID(slices.Compact(ids), i.recheckAfter)
	ids = ids[:min(len(ids), traceDiscovery)]
	if len(ids) > 0 {
		i.recheckAfter = ids[len(ids)-1]
	}
	return ids
}

func (i *Indexer) enqueue(ids []string, visited map[string]bool) {
	for _, id := range ids {
		if !visited[id] && sessionIDValid(id) && !slices.Contains(i.waiting, id) {
			i.waiting = append(i.waiting, id)
		}
	}
}

func (s *historyScan) discover(path string) ([]string, error) {
	info, err := os.Lstat(path)
	if errors.Is(err, fs.ErrNotExist) {
		if s.dir != nil {
			_ = s.dir.Close()
		}
		*s = historyScan{}
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if !info.IsDir() {
		return nil, fmt.Errorf("session discovery: %s is not a directory", path)
	}
	version := historyFileKey(info)
	s.pending = s.covered != version
	if s.dir == nil {
		s.dir, err = os.Open(path)
		if err != nil {
			return nil, err
		}
		s.seen = version
	}
	ids, err := s.dir.Readdirnames(traceDiscovery)
	if err != nil {
		closeErr := s.dir.Close()
		s.dir = nil
		if errors.Is(err, io.EOF) {
			s.covered = s.seen
			s.pending = s.covered != version
			err = nil
		}
		err = errors.Join(err, closeErr)
	}
	return ids, err
}

func (i *Indexer) visit(ctx context.Context, id string, budget *int) bool {
	work := i.working[id]
	if work == nil {
		cursor, err := i.store.traceCursor(ctx, i.root, id)
		if err != nil {
			i.retry(ctx, id, "", err)
			return true
		}
		reader, err := openTraceReader(ctx, i.open, id)
		if err != nil {
			i.retry(ctx, id, "", err)
			return true
		}
		if reader == nil {
			if max(cursor.offset, cursor.pendingOffset) == 0 || cursor.paused && recorded(cursor.rejected) == "" {
				i.healthy(id)
				return true
			}
			if !i.missing[id] {
				i.retry(ctx, id, "", fs.ErrNotExist)
				i.missing[id] = true
				return true
			}
			i.pause(ctx, id, cursor, "", errHistoryChanged)
			return true
		}
		if !reader.compressed && reader.upper < max(cursor.offset, cursor.pendingOffset) {
			_ = reader.close()
			i.pause(ctx, id, cursor, reader.key, errHistoryChanged)
			return true
		}
		if cursor.paused && cursor.rejected != nil && *cursor.rejected == reader.key ||
			!cursor.paused && cursor.settled && recorded(cursor.version) == reader.key && (reader.compressed || reader.upper == cursor.offset) {
			_ = reader.close()
			i.healthy(id)
			return true
		}
		if reader.key == i.partial[id] || reader.key == i.damaged[id] ||
			i.issues[id].key == reader.key && errors.Is(i.issues[id].err, errOversized) {
			_ = reader.close()
			return true
		}
		active := 0
		for _, w := range i.working {
			if reader.compressed == w.reader.compressed {
				active++
			}
		}
		if active >= 4 {
			_ = reader.close()
			return false
		}
		initial := checkpoint{cursor.offset, cursor.prefix}
		work = &traceWork{reader: reader, cursor: cursor, projection: projection{ready: initial, last: initial}}
		i.working[id] = work
		delete(i.missing, id)
	}
	if err := i.advance(ctx, id, work, budget); err != nil {
		if errors.Is(err, errHistoryChanged) || errors.Is(err, errConflict) {
			i.pause(ctx, id, work.cursor, work.reader.key, err)
		} else {
			i.retry(ctx, id, work.reader.key, err)
		}
		i.drop(ctx, id)
	}
	return true
}

func (i *Indexer) advance(ctx context.Context, id string, w *traceWork, budget *int) error {
	ready, err := w.reader.verify(w.cursor)
	if err != nil || !ready {
		return err
	}
	if w.batch == nil {
		batch, err := w.reader.read(&w.projection, i.root, id)
		if err != nil {
			return err
		}
		w.batch = &batch
	}
	b := w.batch
	end := b.saved
	for end < len(b.segments) && end-b.saved < 32 && *budget >= len(b.segments[end].Content) {
		*budget -= len(b.segments[end].Content)
		end++
	}
	allSaved := end == len(b.segments)
	if !allSaved && end == b.saved {
		return nil
	}
	cursor := w.cursor
	if b.end.offset != cursor.offset || b.eof || end > b.saved {
		cursor.version = new(w.reader.key)
		cursor.lineage = nil
		if !allSaved {
			if b.end.offset > cursor.pendingOffset {
				cursor.pendingOffset, cursor.pendingPrefix = b.end.offset, b.end.prefix
			}
			cursor.settled = false
		} else {
			cursor.offset, cursor.prefix = b.end.offset, b.end.prefix
			if cursor.pendingOffset <= cursor.offset {
				cursor.pendingOffset, cursor.pendingPrefix = 0, nil
			}
			cursor.settled = b.eof && !b.partial && !b.damaged && cursor.pendingOffset == 0
			if cursor.pendingOffset == 0 {
				cursor.paused, cursor.rejected = false, nil
			}
			cursor.counts.add(b.counts)
		}
		if err := i.store.writeTrace(ctx, i.root, id, b.segments[b.saved:end], cursor); err != nil {
			return err
		}
		w.cursor = cursor
	}
	b.saved = end
	if allSaved {
		w.batch = nil
		if b.eof {
			i.drop(ctx, id)
			i.healthy(id)
			if b.partial {
				i.partial[id] = w.reader.key
			}
			if b.damaged {
				i.damaged[id] = w.reader.key
			}
		}
	}
	return nil
}

func (i *Indexer) pause(ctx context.Context, id string, cursor traceCursor, key string, reason error) {
	cursor.paused, cursor.rejected = true, &key
	if err := i.store.writeTrace(ctx, i.root, id, nil, cursor); err != nil {
		i.retry(ctx, id, key, err)
		return
	}
	i.log.WarnContext(ctx, "Memory trace source paused", "session_id", id, "error", reason)
	i.healthy(id)
}

func (i *Indexer) retry(ctx context.Context, id, key string, err error) {
	if ctx.Err() != nil {
		return
	}
	previous := i.issues[id]
	if previous.err == nil || previous.err.Error() != err.Error() || previous.key != key {
		i.log.WarnContext(ctx, "Memory trace source will retry", "session_id", id, "error", err)
	}
	i.issues[id] = traceIssue{key, err}
}

func (i *Indexer) drop(ctx context.Context, id string) {
	if work := i.working[id]; work != nil {
		delete(i.working, id)
		if err := work.reader.close(); err != nil {
			i.log.WarnContext(ctx, "Close memory history snapshot", "session_id", id, "error", err)
		}
	}
}

func (i *Indexer) healthy(id string) {
	delete(i.missing, id)
	delete(i.issues, id)
	delete(i.partial, id)
	delete(i.damaged, id)
}

func (i *Indexer) publish(paused []string, counts traceCounts, fault error) {
	var warnings []string
	if i.scans[0].pending || i.scans[1].pending || len(i.waiting)+len(i.working)+len(i.partial) > 0 {
		warnings = append(warnings, LaggingWarning)
	}
	if len(i.damaged) > 0 {
		warnings = append(warnings, fmt.Sprintf("轨迹索引有 %d 个归档的末条记录损坏，归档变更后会重试", len(i.damaged)))
	}
	if fault != nil {
		warnings = append(warnings, "轨迹索引暂时无法扫描历史，将重试")
		if fault.Error() != i.scanError {
			i.log.Warn("Memory trace reconciliation failed", "error", fault)
		}
		i.scanError = fault.Error()
	} else {
		i.scanError = ""
	}
	var oversized, retrying int
	for _, issue := range i.issues {
		if errors.Is(issue.err, errOversized) {
			oversized++
		} else {
			retrying++
		}
	}
	if retrying > 0 {
		warnings = append(warnings, fmt.Sprintf("轨迹索引有 %d 个来源暂时不可用，将重试", retrying))
	}
	if oversized > 0 {
		warnings = append(warnings, fmt.Sprintf("轨迹索引有 %d 个来源的单条记录或工具组超出读取容量，日志变更后会重试", oversized))
	}
	if len(paused) > 0 {
		warnings = append(warnings, pausedSourceWarning(paused))
	}
	if counts.bad > 0 || counts.unmatched > 0 {
		warnings = append(warnings, fmt.Sprintf("轨迹索引已跳过 %d 条异常记录和 %d 条未配对工具记录", counts.bad, counts.unmatched))
	}
	i.store.SetTraceWarnings(warnings)
	if i.coverage != nil {
		if counts.modelTotal > 0 {
			i.coverage("model_name", float64(counts.modelKnown)/float64(counts.modelTotal))
		}
		if counts.workspaceTotal > 0 {
			i.coverage("workspace", float64(counts.workspaceKnown)/float64(counts.workspaceTotal))
		}
	}
}
