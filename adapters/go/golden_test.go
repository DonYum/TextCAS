package textcas

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

type goldenVectorFile struct {
	ReconstructVectors []struct {
		Name         string            `json:"name"`
		ExpectedText string            `json:"expected_text"`
		Manifest     Manifest          `json:"manifest"`
		Chunks       map[string]string `json:"chunks"`
	} `json:"reconstruct_vectors"`
	DiffVectors []struct {
		Name                   string            `json:"name"`
		OldManifest            Manifest          `json:"old_manifest"`
		NewManifest            Manifest          `json:"new_manifest"`
		ExpectedRequiredHashes []string          `json:"expected_required_hashes"`
		ExpectedSkippedChunks  int               `json:"expected_skipped_chunks"`
		ChangedChunksOnly      map[string]string `json:"changed_chunks_only"`
	} `json:"diff_vectors"`
	ReservedTreeVector struct {
		Name     string   `json:"name"`
		Manifest Manifest `json:"manifest"`
	} `json:"reserved_tree_vector"`
	InvalidVectors []struct {
		Name     string   `json:"name"`
		Reason   string   `json:"reason"`
		Manifest Manifest `json:"manifest"`
	} `json:"invalid_vectors"`
	EnhancedDiffVectors []struct {
		Name                      string      `json:"name"`
		OldManifest               Manifest    `json:"old_manifest"`
		NewManifest               Manifest    `json:"new_manifest"`
		Options                   DiffOptions `json:"options"`
		ExpectedHunkHeaders       []string    `json:"expected_hunk_headers"`
		ExpectedUnifiedSubstrings []string    `json:"expected_unified_substrings"`
	} `json:"enhanced_diff_vectors"`
	DraftDiffVectors []struct {
		Name                      string            `json:"name"`
		BaseManifest              Manifest          `json:"base_manifest"`
		DraftText                 string            `json:"draft_text"`
		ExpectedRequiredHashes    []string          `json:"expected_required_hashes"`
		ExpectedSkippedChunks     int               `json:"expected_skipped_chunks"`
		ChangedChunksOnly         map[string]string `json:"changed_chunks_only"`
		ExpectedOldStartLine      int               `json:"expected_old_start_line"`
		ExpectedNewStartLine      int               `json:"expected_new_start_line"`
		ExpectedUnifiedSubstrings []string          `json:"expected_unified_substrings"`
	} `json:"draft_diff_vectors"`
}

type interopVector struct {
	Name            string            `json:"name"`
	Strategy        ChunkStrategy     `json:"strategy"`
	InlineThreshold int               `json:"inline_threshold"`
	ExpectedText    string            `json:"expected_text"`
	Manifest        Manifest          `json:"manifest"`
	Chunks          map[string]string `json:"chunks"`
}

func stringMapToBytes(m map[string]string) map[string][]byte {
	out := make(map[string][]byte, len(m))
	for k, v := range m {
		out[k] = []byte(v)
	}
	return out
}

func loadGoldenVectors(t *testing.T) goldenVectorFile {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "spec", "vectors", "v1-golden-vectors.json"))
	if err != nil {
		t.Fatalf("read golden vectors: %v", err)
	}
	var file goldenVectorFile
	if err := json.Unmarshal(raw, &file); err != nil {
		t.Fatalf("unmarshal golden vectors: %v", err)
	}
	return file
}

func TestGoldenReconstructAndVerifyVectors(t *testing.T) {
	file := loadGoldenVectors(t)
	for _, vec := range file.ReconstructVectors {
		t.Run(vec.Name, func(t *testing.T) {
			chunks := stringMapToBytes(vec.Chunks)
			got, err := ReconstructText(&vec.Manifest, chunks)
			if err != nil {
				t.Fatalf("ReconstructText failed: %v", err)
			}
			if got != vec.ExpectedText {
				t.Fatalf("reconstructed text mismatch:\ngot:  %q\nwant: %q", got, vec.ExpectedText)
			}

			report, err := VerifyManifestIntegrity(&vec.Manifest, chunks)
			if err != nil {
				t.Fatalf("VerifyManifestIntegrity failed: %v", err)
			}
			if report.UniqueChunksVerified != len(vec.Chunks) {
				t.Fatalf("unique chunks verified = %d, want %d", report.UniqueChunksVerified, len(vec.Chunks))
			}

			// Verify ChunkText round-trips identically and matches manifest entries for default strategy.
			chunked := ChunkText(vec.ExpectedText, DefaultChunkConfig())
			if chunked.TotalBytes != vec.Manifest.TotalBytes {
				t.Fatalf("chunked total_bytes = %d, want %d", chunked.TotalBytes, vec.Manifest.TotalBytes)
			}
			if chunked.ContentHash != vec.Manifest.ContentHash {
				t.Fatalf("chunked content_hash = %s, want %s", chunked.ContentHash, vec.Manifest.ContentHash)
			}
			chunkMap := make(map[string][]byte, len(chunked.Chunks))
			for _, c := range chunked.Chunks {
				chunkMap[c.Hash] = c.Bytes
			}
			rebuilt := vec.Manifest
			rebuilt.Entries = chunked.Entries
			rebuiltText, err := ReconstructText(&rebuilt, chunkMap)
			if err != nil {
				t.Fatalf("round-trip reconstruct failed: %v", err)
			}
			if rebuiltText != vec.ExpectedText {
				t.Fatalf("round-trip text mismatch")
			}
		})
	}
}

func TestGoldenTwoStageDiffVectors(t *testing.T) {
	file := loadGoldenVectors(t)
	for _, vec := range file.DiffVectors {
		t.Run(vec.Name, func(t *testing.T) {
			plan, err := PlanDiff(&vec.OldManifest, &vec.NewManifest)
			if err != nil {
				t.Fatalf("PlanDiff failed: %v", err)
			}
			if !reflect.DeepEqual(plan.RequiredHashes, vec.ExpectedRequiredHashes) {
				t.Fatalf("required hashes = %v, want %v", plan.RequiredHashes, vec.ExpectedRequiredHashes)
			}
			if plan.Stats.SkippedChunks != vec.ExpectedSkippedChunks {
				t.Fatalf("skipped chunks = %d, want %d", plan.Stats.SkippedChunks, vec.ExpectedSkippedChunks)
			}
			res, err := ExecuteDiff(&vec.OldManifest, &vec.NewManifest, plan, stringMapToBytes(vec.ChangedChunksOnly))
			if err != nil {
				t.Fatalf("ExecuteDiff failed: %v", err)
			}
			if res.Stats.SkippedChunks != vec.ExpectedSkippedChunks {
				t.Fatalf("result skipped chunks = %d, want %d", res.Stats.SkippedChunks, vec.ExpectedSkippedChunks)
			}
			if res.Stats.LoadedChunks != len(vec.ExpectedRequiredHashes) {
				t.Fatalf("loaded chunks = %d, want %d", res.Stats.LoadedChunks, len(vec.ExpectedRequiredHashes))
			}
			unified := FormatUnifiedDiff(res)
			if !strings.Contains(unified, "restored_from") {
				t.Fatalf("expected unified diff to contain restored_from:\n%s", unified)
			}
		})
	}
}

func TestGoldenReservedTreeAndInvalidVectors(t *testing.T) {
	file := loadGoldenVectors(t)
	t.Run(file.ReservedTreeVector.Name, func(t *testing.T) {
		m := &file.ReservedTreeVector.Manifest
		if err := m.ValidateStructure(); err != nil {
			t.Fatalf("expected valid structure for tree manifest, got %v", err)
		}
		req, err := RequiredChunkHashes(m)
		if err != nil || len(req) != 1 {
			t.Fatalf("expected 1 required hash, got %v err=%v", req, err)
		}
		if _, err := ReconstructText(m, nil); !errors.Is(err, ErrMissingChunk) {
			t.Fatalf("expected ErrMissingChunk when tree payload missing, got %v", err)
		}
		plan, err := PlanDiff(m, m)
		if err != nil || len(plan.RequiredHashes) != 0 {
			t.Fatalf("expected identical tree PlanDiff with 0 required hashes, got %+v err=%v", plan, err)
		}
	})

	for _, vec := range file.InvalidVectors {
		t.Run(vec.Name, func(t *testing.T) {
			if err := vec.Manifest.ValidateStructure(); err == nil {
				t.Fatalf("expected validation error for %s (%s)", vec.Name, vec.Reason)
			}
		})
	}
}

func TestGoldenEnhancedAndDraftDiffVectors(t *testing.T) {
	file := loadGoldenVectors(t)

	for _, vec := range file.EnhancedDiffVectors {
		t.Run(vec.Name, func(t *testing.T) {
			plan, err := PlanDiff(&vec.OldManifest, &vec.NewManifest)
			if err != nil {
				t.Fatalf("PlanDiff failed: %v", err)
			}
			res, err := ExecuteDiffWithOptions(&vec.OldManifest, &vec.NewManifest, plan, nil, vec.Options)
			if err != nil {
				t.Fatalf("ExecuteDiffWithOptions failed: %v", err)
			}
			unified := FormatUnifiedDiff(res)
			for _, header := range vec.ExpectedHunkHeaders {
				if !strings.Contains(unified, header) {
					t.Fatalf("missing expected header %q in:\n%s", header, unified)
				}
			}
			for _, snippet := range vec.ExpectedUnifiedSubstrings {
				if !strings.Contains(unified, snippet) {
					t.Fatalf("missing expected snippet %q in:\n%s", snippet, unified)
				}
			}
		})
	}

	for _, vec := range file.DraftDiffVectors {
		t.Run(vec.Name, func(t *testing.T) {
			plan, err := PlanDiffAgainstText(&vec.BaseManifest, vec.DraftText, DefaultChunkConfig())
			if err != nil {
				t.Fatalf("PlanDiffAgainstText failed: %v", err)
			}
			if !reflect.DeepEqual(plan.RequiredHashes, vec.ExpectedRequiredHashes) {
				t.Fatalf("required hashes = %v, want %v", plan.RequiredHashes, vec.ExpectedRequiredHashes)
			}
			if plan.Stats.SkippedChunks != vec.ExpectedSkippedChunks {
				t.Fatalf("skipped chunks = %d, want %d", plan.Stats.SkippedChunks, vec.ExpectedSkippedChunks)
			}
			ctxLines := 0
			res, err := ExecuteDiffAgainstText(
				&vec.BaseManifest,
				vec.DraftText,
				plan,
				stringMapToBytes(vec.ChangedChunksOnly),
				DiffOptions{ContextLines: &ctxLines, InlineDiff: true},
			)
			if err != nil {
				t.Fatalf("ExecuteDiffAgainstText failed: %v", err)
			}
			if len(res.Hunks) == 0 || res.Hunks[0].OldStartLine == nil || *res.Hunks[0].OldStartLine != vec.ExpectedOldStartLine {
				t.Fatalf("unexpected old start line: %+v", res.Hunks)
			}
			if res.Hunks[0].NewStartLine == nil || *res.Hunks[0].NewStartLine != vec.ExpectedNewStartLine {
				t.Fatalf("unexpected new start line: %+v", res.Hunks)
			}
			unified := FormatUnifiedDiff(res)
			for _, snippet := range vec.ExpectedUnifiedSubstrings {
				if !strings.Contains(unified, snippet) {
					t.Fatalf("missing expected snippet %q in:\n%s", snippet, unified)
				}
			}
		})
	}
}

func TestInteropVectorsExactChunkingAndReconstruction(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "spec", "vectors", "v1-interop.json"))
	if err != nil {
		t.Fatalf("read interop vectors: %v", err)
	}
	var cases []interopVector
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatalf("unmarshal interop vectors: %v", err)
	}

	for _, tc := range cases {
		t.Run(tc.Name, func(t *testing.T) {
			chunked := ChunkText(tc.ExpectedText, ChunkConfig{
				Strategy:        tc.Strategy,
				InlineThreshold: tc.InlineThreshold,
				HashAlg:         HashAlgSHA256,
			})
			if !reflect.DeepEqual(chunked.Entries, tc.Manifest.Entries) {
				t.Fatalf("entries mismatch for %s:\ngot:  %+v\nwant: %+v", tc.Name, chunked.Entries, tc.Manifest.Entries)
			}
			if chunked.TotalBytes != tc.Manifest.TotalBytes {
				t.Fatalf("total_bytes = %d, want %d", chunked.TotalBytes, tc.Manifest.TotalBytes)
			}
			if chunked.ContentHash != tc.Manifest.ContentHash {
				t.Fatalf("content_hash = %s, want %s", chunked.ContentHash, tc.Manifest.ContentHash)
			}
			reconstructed, err := ReconstructText(&tc.Manifest, stringMapToBytes(tc.Chunks))
			if err != nil {
				t.Fatalf("ReconstructText failed: %v", err)
			}
			if reconstructed != tc.ExpectedText {
				t.Fatalf("reconstructed mismatch: got %q want %q", reconstructed, tc.ExpectedText)
			}
		})
	}
}

func TestIntegrityRejectionOnCorruption(t *testing.T) {
	badUTF8 := []byte{0xff, 0xfe, 0xfd}
	badHash := SHA256Hex(badUTF8)
	if _, err := VerifyChunk(HashAlgSHA256, badHash, 3, badUTF8); !errors.Is(err, ErrInvalidUTF8) {
		t.Fatalf("expected ErrInvalidUTF8, got %v", err)
	}
	if _, err := VerifyChunk(HashAlgSHA256, badHash, 4, badUTF8); !errors.Is(err, ErrSizeMismatch) {
		t.Fatalf("expected ErrSizeMismatch, got %v", err)
	}
	if _, err := VerifyChunk(HashAlgSHA256, strings.Repeat("0", 64), 3, []byte("abc")); !errors.Is(err, ErrHashMismatch) {
		t.Fatalf("expected ErrHashMismatch, got %v", err)
	}
}

type treeVectorFile struct {
	Text  string            `json:"text"`
	Blobs map[string]string `json:"blobs"`
	Cases []struct {
		Name      string            `json:"name"`
		Manifest  Manifest          `json:"manifest"`
		Error     *string           `json:"error"`
		Overrides map[string]string `json:"overrides"`
	} `json:"cases"`
}

func TestTreeVectors(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "spec", "vectors", "v1-trees.json"))
	if err != nil {
		t.Fatalf("read v1-trees.json: %v", err)
	}
	var fixture treeVectorFile
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("unmarshal v1-trees.json: %v", err)
	}
	if len(fixture.Cases) != 10 {
		t.Fatalf("expected 10 tree vector cases, got %d", len(fixture.Cases))
	}

	for _, tc := range fixture.Cases {
		t.Run(tc.Name, func(t *testing.T) {
			blobs := make(map[string][]byte, len(fixture.Blobs)+len(tc.Overrides))
			for k, v := range fixture.Blobs {
				blobs[k] = []byte(v)
			}
			for k, v := range tc.Overrides {
				blobs[k] = []byte(v)
			}

			gotText, recErr := ReconstructText(&tc.Manifest, blobs)
			report, verErr := VerifyManifestIntegrity(&tc.Manifest, blobs)

			if tc.Error == nil {
				if recErr != nil {
					t.Fatalf("ReconstructText failed: %v", recErr)
				}
				if gotText != fixture.Text {
					t.Fatalf("reconstructed text mismatch: got %q want %q", gotText, fixture.Text)
				}
				if verErr != nil {
					t.Fatalf("VerifyManifestIntegrity failed: %v", verErr)
				}
				if report.UniqueChunksVerified != 4 || report.ChunkEntries != 4 {
					t.Fatalf("unexpected verify report: %+v", report)
				}

				// Progressive MissingChunks resolution from outside in.
				fetched := make(map[string][]byte)
				rounds := 0
				for {
					missing, err := MissingChunks(&tc.Manifest, fetched)
					if err != nil {
						t.Fatalf("MissingChunks round %d: %v", rounds, err)
					}
					if len(missing) == 0 {
						break
					}
					rounds++
					for _, h := range missing {
						fetched[h] = blobs[h]
					}
				}
				if rounds != 3 {
					t.Fatalf("expected 3 progressive fetch rounds (depth2 -> depth1 -> leaves), got %d", rounds)
				}
				progressiveText, err := ReconstructText(&tc.Manifest, fetched)
				if err != nil || progressiveText != fixture.Text {
					t.Fatalf("progressive reconstruct mismatch: text=%q err=%v", progressiveText, err)
				}
				return
			}

			if recErr == nil || verErr == nil {
				t.Fatalf("expected error kind %q, got recErr=%v verErr=%v", *tc.Error, recErr, verErr)
			}
			var wantErr error
			switch *tc.Error {
			case "hash":
				wantErr = ErrHashMismatch
			case "size":
				wantErr = ErrSizeMismatch
			case "tree":
				wantErr = ErrInvalidTree
			default:
				t.Fatalf("unknown expected error kind %q", *tc.Error)
			}
			if !errors.Is(recErr, wantErr) {
				t.Fatalf("ReconstructText error = %v, want %v (%s)", recErr, wantErr, *tc.Error)
			}
			if !errors.Is(verErr, wantErr) {
				t.Fatalf("VerifyManifestIntegrity error = %v, want %v (%s)", verErr, wantErr, *tc.Error)
			}
		})
	}
}

func TestTreeDiffProgressiveAndSharedSubtrees(t *testing.T) {
	// Build a depth-12 tree identical to crates/textcas-core/tests/trees.rs:
	// shared_tree_at_depth_limit_expands_only_changed_copy.
	blobs := make(map[string][]byte)
	leafData := []byte("a\n")
	leafHash := SHA256Hex(leafData)
	blobs[leafHash] = leafData

	entry := ManifestEntry{Type: EntryTypeChunk, Hash: leafHash, Size: 2}
	for d := uint32(1); d <= MaxTreeDepth; d++ {
		depth := d
		nodeBytes, err := marshalCanonicalTreeNode(treeNode{
			Depth:   depth,
			Entries: []ManifestEntry{entry},
		})
		if err != nil {
			t.Fatalf("marshal tree node depth %d: %v", d, err)
		}
		h := SHA256Hex(nodeBytes)
		blobs[h] = nodeBytes
		entry = ManifestEntry{Type: EntryTypeTree, Hash: h, Size: 2, Depth: &depth}
	}

	makeManifest := func(ver uint64, entries []ManifestEntry, text string) *Manifest {
		var pv *uint64
		if ver > 1 {
			p := ver - 1
			pv = &p
		}
		return &Manifest{
			Schema:        SchemaVersion,
			HashAlg:       HashAlgSHA256,
			ScopeID:       "s",
			DocID:         "d",
			Version:       ver,
			ParentVersion: pv,
			CreatedAt:     "2026-12-30T00:00:00Z",
			TotalBytes:    uint64(len(text)),
			ContentHash:   SHA256Hex([]byte(text)),
			Entries:       entries,
		}
	}

	oldM := makeManifest(1, []ManifestEntry{entry, {Type: EntryTypeInline, Text: "b\n"}}, "a\nb\n")
	newM := makeManifest(2, []ManifestEntry{entry, entry}, "a\na\n")

	gotNew, err := ReconstructText(newM, blobs)
	if err != nil || gotNew != "a\na\n" {
		t.Fatalf("reconstruct depth-12 tree failed: got=%q err=%v", gotNew, err)
	}

	// Diff in both directions: only the changed copy is expanded level by level, and the
	// unchanged first copy stays skipped.
	for _, pair := range [][2]*Manifest{{oldM, newM}, {newM, oldM}} {
		plan, err := PlanDiff(pair[0], pair[1])
		if err != nil {
			t.Fatalf("PlanDiff: %v", err)
		}
		fetched := make(map[string][]byte)
		for step := uint32(0); step <= MaxTreeDepth; step++ {
			need, err := plan.MissingHashes(HashAlgSHA256, fetched)
			if err != nil {
				t.Fatalf("MissingHashes step %d: %v", step, err)
			}
			if len(need) != 1 {
				t.Fatalf("expected 1 missing hash at step %d, got %d (%v)", step, len(need), need)
			}
			fetched[need[0]] = blobs[need[0]]
		}
		need, err := plan.MissingHashes(HashAlgSHA256, fetched)
		if err != nil || len(need) != 0 {
			t.Fatalf("expected 0 remaining missing hashes, got %v err=%v", need, err)
		}
		res, err := ExecuteDiff(pair[0], pair[1], plan, fetched)
		if err != nil {
			t.Fatalf("ExecuteDiff: %v", err)
		}
		if len(res.Hunks) != 1 || res.Hunks[0].OldByteRange != (ByteRange{Start: 2, End: 4}) {
			t.Fatalf("unexpected tree diff hunks: %+v", res.Hunks)
		}
		if res.Hunks[0].OldEntryRange != (Range{Start: 1, End: 2}) {
			t.Fatalf("expected projected root entry range 1..2, got %+v", res.Hunks[0].OldEntryRange)
		}
		if res.Stats.SkippedChunks != 1 {
			t.Fatalf("expected 1 skipped unchanged tree, got %d", res.Stats.SkippedChunks)
		}
	}

	// Draft diff against a tree manifest: unchanged subtree is never loaded, changed subtree expands cleanly.
	draftText := "a\nc\n"
	draftPlan, err := PlanDiffAgainstText(newM, draftText, DefaultChunkConfig())
	if err != nil {
		t.Fatalf("PlanDiffAgainstText: %v", err)
	}
	draftFetched := make(map[string][]byte)
	for {
		need, err := draftPlan.MissingHashes(HashAlgSHA256, draftFetched)
		if err != nil {
			t.Fatalf("draft MissingHashes: %v", err)
		}
		if len(need) == 0 {
			break
		}
		for _, h := range need {
			draftFetched[h] = blobs[h]
		}
	}
	ctxZero := 0
	draftRes, err := ExecuteDiffAgainstText(newM, draftText, draftPlan, draftFetched, DiffOptions{ContextLines: &ctxZero})
	if err != nil {
		t.Fatalf("ExecuteDiffAgainstText: %v", err)
	}
	if len(draftRes.Hunks) != 1 || draftRes.Hunks[0].OldByteRange != (ByteRange{Start: 2, End: 4}) {
		t.Fatalf("unexpected draft tree diff hunks: %+v", draftRes.Hunks)
	}
	if draftRes.Hunks[0].OldStartLine == nil || *draftRes.Hunks[0].OldStartLine != 2 {
		t.Fatalf("expected OldStartLine=2, got %+v", draftRes.Hunks[0].OldStartLine)
	}
	unified := FormatUnifiedDiff(draftRes)
	if !strings.Contains(unified, "-a\n") || !strings.Contains(unified, "+c\n") {
		t.Fatalf("unexpected unified draft tree diff:\n%s", unified)
	}
}

func TestTreeVsLeafSameHashDiffDirections(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "spec", "vectors", "v1-trees.json"))
	if err != nil {
		t.Fatalf("read v1-trees.json: %v", err)
	}
	var fixture treeVectorFile
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("unmarshal v1-trees.json: %v", err)
	}

	blobs := make(map[string][]byte, len(fixture.Blobs))
	for k, v := range fixture.Blobs {
		blobs[k] = []byte(v)
	}

	// v1: valid nested_shared tree (reconstructs to 20 bytes)
	v1 := fixture.Cases[0].Manifest
	rootHash := v1.Entries[0].Hash
	rootJSON := fixture.Blobs[rootHash]
	if len(rootJSON) != 243 {
		t.Fatalf("expected root tree JSON length 243, got %d", len(rootJSON))
	}

	// v2: plain leaf chunk reusing the exact same rootHash, reconstructing to the 243-byte JSON text
	parent1 := uint64(1)
	v2 := Manifest{
		Schema:        SchemaVersion,
		HashAlg:       HashAlgSHA256,
		ScopeID:       v1.ScopeID,
		DocID:         v1.DocID,
		Version:       2,
		ParentVersion: &parent1,
		CreatedAt:     "2026-12-30T00:01:00Z",
		TotalBytes:    uint64(len(rootJSON)),
		ContentHash:   SHA256Hex([]byte(rootJSON)),
		Entries: []ManifestEntry{
			{Type: EntryTypeChunk, Hash: rootHash, Size: uint64(len(rootJSON))},
		},
	}

	// Both manifests must independently pass integrity verification.
	t1, err := ReconstructText(&v1, blobs)
	if err != nil || t1 != fixture.Text || len(t1) != 20 {
		t.Fatalf("v1 reconstruct failed: len=%d err=%v", len(t1), err)
	}
	t2, err := ReconstructText(&v2, blobs)
	if err != nil || t2 != rootJSON || len(t2) != 243 {
		t.Fatalf("v2 reconstruct failed: len=%d err=%v", len(t2), err)
	}

	resolveAll := func(t *testing.T, plan *DiffPlan) map[string][]byte {
		t.Helper()
		fetched := make(map[string][]byte)
		for {
			need, err := plan.MissingHashes(HashAlgSHA256, fetched)
			if err != nil {
				t.Fatalf("MissingHashes: %v", err)
			}
			if len(need) == 0 {
				return fetched
			}
			for _, h := range need {
				b, ok := blobs[h]
				if !ok {
					t.Fatalf("missing fixture blob %s", h)
				}
				fetched[h] = b
			}
		}
	}

	// 1. Forward: tree (v1) -> leaf chunk (v2) with identical hash
	t.Run("forward_tree_to_leaf", func(t *testing.T) {
		plan, err := PlanDiff(&v1, &v2)
		if err != nil {
			t.Fatalf("PlanDiff(v1, v2): %v", err)
		}
		if plan.Stats.IsIdentical {
			t.Fatalf("PlanDiff(v1, v2) falsely reported IsIdentical=true")
		}
		fetched := resolveAll(t, plan)
		res, err := ExecuteDiff(&v1, &v2, plan, fetched)
		if err != nil {
			t.Fatalf("ExecuteDiff(v1, v2): %v", err)
		}
		if res.Stats.IsIdentical || len(res.Hunks) != 1 {
			t.Fatalf("expected 1 hunk for v1->v2, got stats=%+v hunks=%d", res.Stats, len(res.Hunks))
		}
	})

	// 2. Reverse: leaf chunk (v2) -> tree (v1) with identical hash
	t.Run("reverse_leaf_to_tree", func(t *testing.T) {
		plan, err := PlanDiff(&v2, &v1)
		if err != nil {
			t.Fatalf("PlanDiff(v2, v1): %v", err)
		}
		if plan.Stats.IsIdentical {
			t.Fatalf("PlanDiff(v2, v1) falsely reported IsIdentical=true")
		}
		fetched := resolveAll(t, plan)
		res, err := ExecuteDiff(&v2, &v1, plan, fetched)
		if err != nil {
			t.Fatalf("ExecuteDiff(v2, v1): %v", err)
		}
		if res.Stats.IsIdentical || len(res.Hunks) != 1 {
			t.Fatalf("expected 1 hunk for v2->v1, got stats=%+v hunks=%d", res.Stats, len(res.Hunks))
		}
	})

	// 3. Draft: tree (v1) vs raw node JSON text (both default inline threshold and chunk threshold=0)
	for _, tc := range []struct {
		name string
		cfg  ChunkConfig
	}{
		{"draft_inline_default", DefaultChunkConfig()},
		{"draft_chunk_threshold_0", ChunkConfig{InlineThreshold: 0, Strategy: StrategyMarkdown, HashAlg: HashAlgSHA256}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			plan, err := PlanDiffAgainstText(&v1, rootJSON, tc.cfg)
			if err != nil {
				t.Fatalf("PlanDiffAgainstText: %v", err)
			}
			if plan.Stats.IsIdentical {
				t.Fatalf("PlanDiffAgainstText falsely reported IsIdentical=true")
			}
			fetched := resolveAll(t, plan)
			res, err := ExecuteDiffAgainstText(&v1, rootJSON, plan, fetched, DiffOptions{})
			if err != nil {
				t.Fatalf("ExecuteDiffAgainstText: %v", err)
			}
			if res.Stats.IsIdentical || len(res.Hunks) != 1 {
				t.Fatalf("expected 1 hunk for draft diff, got stats=%+v hunks=%d", res.Stats, len(res.Hunks))
			}
		})
	}

	// 4. Unchanged tree + trailing leaf with same hash: unchanged tree is NOT expanded!
	t.Run("unchanged_tree_plus_leaf_same_hash_skips_tree_expansion", func(t *testing.T) {
		combinedText := fixture.Text + rootJSON
		combined := Manifest{
			Schema:        SchemaVersion,
			HashAlg:       HashAlgSHA256,
			ScopeID:       v1.ScopeID,
			DocID:         v1.DocID,
			Version:       2,
			ParentVersion: &parent1,
			CreatedAt:     "2026-12-30T00:02:00Z",
			TotalBytes:    uint64(len(combinedText)),
			ContentHash:   SHA256Hex([]byte(combinedText)),
			Entries: []ManifestEntry{
				v1.Entries[0],
				{Type: EntryTypeChunk, Hash: rootHash, Size: uint64(len(rootJSON))},
			},
		}
		plan, err := PlanDiff(&combined, &v1)
		if err != nil {
			t.Fatalf("PlanDiff: %v", err)
		}
		onlyRoot := map[string][]byte{rootHash: blobs[rootHash]}
		need, err := plan.MissingHashes(HashAlgSHA256, onlyRoot)
		if err != nil || len(need) != 0 {
			t.Fatalf("expected 0 extra fetches beyond rootHash, got need=%v err=%v", need, err)
		}
		res, err := ExecuteDiff(&combined, &v1, plan, onlyRoot)
		if err != nil {
			t.Fatalf("ExecuteDiff: %v", err)
		}
		if res.Stats.SkippedChunks != 1 || res.Stats.LoadedChunks != 1 || len(res.Hunks) != 1 {
			t.Fatalf("unexpected stats/hunks: stats=%+v hunks=%+v", res.Stats, res.Hunks)
		}
		if res.Hunks[0].OldEntryRange != (Range{Start: 1, End: 2}) {
			t.Fatalf("expected OldEntryRange 1..2, got %+v", res.Hunks[0].OldEntryRange)
		}
	})
}

func TestConflictingInlineDiff(t *testing.T) {
	old := &Manifest{Schema: 1, ScopeID: "s", DocID: "d", Version: 1, CreatedAt: "2026-01-01T00:00:00Z", HashAlg: HashAlgSHA256, TotalBytes: 4, ContentHash: SHA256Hex([]byte("east")), Entries: []ManifestEntry{{Type: EntryTypeInline, Text: "left"}}}
	other := *old
	other.Entries = []ManifestEntry{{Type: EntryTypeInline, Text: "ea"}, {Type: EntryTypeInline, Text: "st"}}
	if _, err := PlanDiff(old, &other); !errors.Is(err, ErrInvalidDiffPlan) {
		t.Fatalf("contradictory version: %v", err)
	}
	if _, err := PlanDiffAgainstText(old, "east", ChunkConfig{InlineThreshold: 0}); !errors.Is(err, ErrInvalidDiffPlan) {
		t.Fatalf("contradictory draft: %v", err)
	}
}
