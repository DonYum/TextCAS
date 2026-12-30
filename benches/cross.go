package main

import (
	"encoding/json"
	tc "github.com/DonYum/TextCAS/adapters/go"
	"os"
	"time"
)

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

func measure(f func()) []int64 {
	for i := 0; i < 3; i++ {
		f()
	}
	samples := make([]int64, 100)
	for i := range samples {
		start := time.Now()
		f()
		samples[i] = time.Since(start).Nanoseconds()
	}
	return samples
}

func main() {
	path := os.Args[1]
	a := string(must(os.ReadFile(path)))
	b := string(must(os.ReadFile(path + ".edit")))
	cfg := tc.ChunkConfig{Strategy: tc.StrategyParagraph, HashAlg: tc.HashAlgSHA256}
	all := map[string][]byte{}
	manifest := func(text string, v uint64) *tc.Manifest {
		d := tc.ChunkText(text, cfg)
		for _, c := range d.Chunks {
			all[c.Hash] = c.Bytes
		}
		m := &tc.Manifest{Schema: 1, HashAlg: cfg.HashAlg, ScopeID: "bench", DocID: "file", Version: v,
			CreatedAt: "2026-01-01T00:00:00Z", ContentHash: d.ContentHash, TotalBytes: d.TotalBytes, Entries: d.Entries}
		if v == 2 {
			prev := uint64(1)
			m.ParentVersion = &prev
		}
		return m
	}
	old, newDoc := manifest(a, 1), manifest(b, 2)
	plan := func() *tc.DiffPlan { return must(tc.PlanDiff(old, newDoc)) }
	changed := map[string][]byte{}
	for _, h := range plan().RequiredHashes {
		changed[h] = all[h]
	}
	ctx := 3
	opts := tc.DiffOptions{ContextLines: &ctx, InlineDiff: true}
	diff := func() *tc.DiffResult { return must(tc.ExecuteDiffWithOptions(old, newDoc, plan(), changed, opts)) }
	result := diff()
	if result.Stats.IsIdentical || len(result.Hunks) == 0 {
		panic("missing diff")
	}
	out := map[string]any{"chunk": measure(func() { tc.ChunkText(a, cfg) }),
		"diff": measure(func() { diff() }), "hash": newDoc.ContentHash, "entries": len(newDoc.Entries), "loaded": result.Stats.LoadedChunks}
	if err := json.NewEncoder(os.Stdout).Encode(out); err != nil {
		panic(err)
	}
}
