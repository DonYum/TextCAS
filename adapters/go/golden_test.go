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
		if _, err := ReconstructText(m, nil); !errors.Is(err, ErrUnsupportedEntryType) {
			t.Fatalf("expected ErrUnsupportedEntryType, got %v", err)
		}
		if _, err := PlanDiff(m, m); !errors.Is(err, ErrUnsupportedEntryType) {
			t.Fatalf("expected ErrUnsupportedEntryType on PlanDiff, got %v", err)
		}
		if _, err := RequiredChunkHashes(m); !errors.Is(err, ErrUnsupportedEntryType) {
			t.Fatalf("expected ErrUnsupportedEntryType on RequiredChunkHashes, got %v", err)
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
