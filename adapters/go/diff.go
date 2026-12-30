package textcas

import (
	"fmt"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"
)

// Range represents a half-open [Start, End) index or byte range.
type Range struct {
	Start int `json:"start"`
	End   int `json:"end"`
}

// ByteRange represents a half-open [Start, End) UTF-8 byte range.
type ByteRange struct {
	Start uint64 `json:"start"`
	End   uint64 `json:"end"`
}

// PlanSegmentKind marks whether a Stage-1 DiffPlan segment is unchanged or changed.
type PlanSegmentKind string

const (
	PlanSegmentUnchanged PlanSegmentKind = "unchanged"
	PlanSegmentChanged   PlanSegmentKind = "changed"
)

// PlanSegment is a contiguous segment in a Stage-1 DiffPlan.
type PlanSegment struct {
	Kind          PlanSegmentKind `json:"kind"`
	OldEntryRange Range           `json:"old_entry_range"`
	NewEntryRange Range           `json:"new_entry_range"`
	OldByteRange  ByteRange       `json:"old_byte_range"`
	NewByteRange  ByteRange       `json:"new_byte_range"`
	SkippedChunks int             `json:"skipped_chunks,omitempty"`
}

// DiffPlanStats captures statistics from Stage-1 Manifest diff planning.
type DiffPlanStats struct {
	IsIdentical          bool `json:"is_identical"`
	UnchangedEntries     int  `json:"unchanged_entries"`
	SkippedChunks        int  `json:"skipped_chunks"`
	RequiredUniqueChunks int  `json:"required_unique_chunks"`
	ChangedSegments      int  `json:"changed_segments"`
}

// DiffPlan is the output of Stage-1 Sans-I/O diff planning (PlanDiff / PlanDiffAgainstText).
type DiffPlan struct {
	Segments       []PlanSegment `json:"segments"`
	RequiredHashes []string      `json:"required_hashes"`
	Stats          DiffPlanStats `json:"stats"`
}

// DiffOptions configures Stage-2 fine-grained diff execution.
type DiffOptions struct {
	ContextLines *int `json:"context_lines,omitempty"`
	InlineDiff   bool `json:"inline_diff"`
}

// DiffLineKind tags a line inside a Stage-2 DiffHunk.
type DiffLineKind string

const (
	DiffLineEqual  DiffLineKind = "equal"
	DiffLineDelete DiffLineKind = "delete"
	DiffLineInsert DiffLineKind = "insert"
)

// InlineSpanKind tags an inline highlight span within a DiffLine.
type InlineSpanKind string

const (
	InlineSpanEqual  InlineSpanKind = "equal"
	InlineSpanDelete InlineSpanKind = "delete"
	InlineSpanInsert InlineSpanKind = "insert"
)

// InlineSpan is a UTF-8 byte range inside DiffLine.Text representing an inline highlight span.
type InlineSpan struct {
	Kind      InlineSpanKind `json:"kind"`
	ByteRange Range          `json:"byte_range"`
}

// DiffLine is a single line inside a DiffHunk.
type DiffLine struct {
	Kind        DiffLineKind `json:"kind"`
	Text        string       `json:"text"`
	InlineSpans []InlineSpan `json:"inline_spans,omitempty"`
}

// DiffHunk is a fine-grained line diff hunk within a changed manifest span.
type DiffHunk struct {
	OldEntryRange Range      `json:"old_entry_range"`
	NewEntryRange Range      `json:"new_entry_range"`
	OldByteRange  ByteRange  `json:"old_byte_range"`
	NewByteRange  ByteRange  `json:"new_byte_range"`
	OldStartLine  *int       `json:"old_start_line,omitempty"`
	OldLineCount  int        `json:"old_line_count"`
	NewStartLine  *int       `json:"new_start_line,omitempty"`
	NewLineCount  int        `json:"new_line_count"`
	Lines         []DiffLine `json:"lines"`
}

// DiffStats summarizes a completed two-stage DiffResult.
type DiffStats struct {
	IsIdentical   bool `json:"is_identical"`
	SkippedChunks int  `json:"skipped_chunks"`
	LoadedChunks  int  `json:"loaded_chunks"`
	Hunks         int  `json:"hunks"`
	AddedLines    int  `json:"added_lines"`
	DeletedLines  int  `json:"deleted_lines"`
}

// DiffResult is the output of Stage-2 Sans-I/O diff execution.
type DiffResult struct {
	ScopeID    string     `json:"scope_id"`
	DocID      string     `json:"doc_id"`
	OldVersion uint64     `json:"old_version"`
	NewVersion *uint64    `json:"new_version"`
	NewLabel   *string    `json:"new_label,omitempty"`
	Hunks      []DiffHunk `json:"hunks"`
	Stats      DiffStats  `json:"stats"`
}

// PlanDiff (Stage 1, zero I/O) aligns two manifests by entry content signature, skipping
// unchanged entries and returning only the unique chunk hashes needed for Stage 2.
func PlanDiff(oldM, newM *Manifest) (*DiffPlan, error) {
	if err := oldM.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := newM.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := oldM.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	if err := newM.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	if oldM.HashAlg != newM.HashAlg {
		return nil, fmt.Errorf("%w: %s vs %s", ErrHashAlgorithmMismatch, oldM.HashAlg, newM.HashAlg)
	}
	return planEntries(
		oldM.HashAlg,
		oldM.Entries, oldM.TotalBytes, oldM.ContentHash,
		newM.Entries, newM.TotalBytes, newM.ContentHash,
		true,
	)
}

// PlanDiffAgainstText (Stage 1, zero I/O) plans a two-stage diff between a stored Manifest
// and unpersisted draftText without writing anything to storage.
func PlanDiffAgainstText(manifest *Manifest, draftText string, cfg ChunkConfig) (*DiffPlan, error) {
	if err := manifest.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := manifest.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	alg := cfg.HashAlg
	if alg == "" {
		alg = HashAlgSHA256
	}
	if manifest.HashAlg != alg {
		return nil, fmt.Errorf("%w: %s vs %s", ErrHashAlgorithmMismatch, manifest.HashAlg, alg)
	}
	draft := ChunkText(draftText, cfg)
	return planEntries(
		manifest.HashAlg,
		manifest.Entries, manifest.TotalBytes, manifest.ContentHash,
		draft.Entries, draft.TotalBytes, draft.ContentHash,
		false,
	)
}

func planEntries(
	alg HashAlg,
	oldEntries []ManifestEntry, oldTotal uint64, oldHash string,
	newEntries []ManifestEntry, newTotal uint64, newHash string,
	collectNewChunks bool,
) (*DiffPlan, error) {
	if oldHash == newHash && oldTotal == newTotal {
		skipped := countChunkEntries(oldEntries)
		var segments []PlanSegment
		if len(oldEntries) > 0 || len(newEntries) > 0 {
			segments = []PlanSegment{{
				Kind:          PlanSegmentUnchanged,
				OldEntryRange: Range{Start: 0, End: len(oldEntries)},
				NewEntryRange: Range{Start: 0, End: len(newEntries)},
				OldByteRange:  ByteRange{Start: 0, End: oldTotal},
				NewByteRange:  ByteRange{Start: 0, End: newTotal},
				SkippedChunks: skipped,
			}}
		}
		return &DiffPlan{
			Segments:       segments,
			RequiredHashes: []string{},
			Stats: DiffPlanStats{
				IsIdentical:          true,
				UnchangedEntries:     len(oldEntries),
				SkippedChunks:        skipped,
				RequiredUniqueChunks: 0,
				ChangedSegments:      0,
			},
		}, nil
	}

	oldSigs, err := entrySignatures(alg, oldEntries)
	if err != nil {
		return nil, err
	}
	newSigs, err := entrySignatures(alg, newEntries)
	if err != nil {
		return nil, err
	}
	oldOffsets := computeEntryByteOffsets(oldEntries)
	newOffsets := computeEntryByteOffsets(newEntries)

	ops := diffSlicesPatience(oldSigs, newSigs)
	segments := make([]PlanSegment, 0, len(ops))
	reqSet := make(map[string]struct{})
	unchangedEntries := 0
	skippedChunks := 0
	changedSegments := 0

	for _, op := range ops {
		switch op.kind {
		case opEqual:
			cnt := countChunkEntries(oldEntries[op.oldStart:op.oldEnd])
			unchangedEntries += op.oldEnd - op.oldStart
			skippedChunks += cnt
			segments = append(segments, PlanSegment{
				Kind:          PlanSegmentUnchanged,
				OldEntryRange: Range{Start: op.oldStart, End: op.oldEnd},
				NewEntryRange: Range{Start: op.newStart, End: op.newEnd},
				OldByteRange:  ByteRange{Start: oldOffsets[op.oldStart], End: oldOffsets[op.oldEnd]},
				NewByteRange:  ByteRange{Start: newOffsets[op.newStart], End: newOffsets[op.newEnd]},
				SkippedChunks: cnt,
			})
		case opDelete:
			collectChunkHashes(oldEntries[op.oldStart:op.oldEnd], reqSet)
			changedSegments++
			segments = append(segments, PlanSegment{
				Kind:          PlanSegmentChanged,
				OldEntryRange: Range{Start: op.oldStart, End: op.oldEnd},
				NewEntryRange: Range{Start: op.newStart, End: op.newEnd},
				OldByteRange:  ByteRange{Start: oldOffsets[op.oldStart], End: oldOffsets[op.oldEnd]},
				NewByteRange:  ByteRange{Start: newOffsets[op.newStart], End: newOffsets[op.newEnd]},
			})
		case opInsert:
			if collectNewChunks {
				collectChunkHashes(newEntries[op.newStart:op.newEnd], reqSet)
			}
			changedSegments++
			segments = append(segments, PlanSegment{
				Kind:          PlanSegmentChanged,
				OldEntryRange: Range{Start: op.oldStart, End: op.oldEnd},
				NewEntryRange: Range{Start: op.newStart, End: op.newEnd},
				OldByteRange:  ByteRange{Start: oldOffsets[op.oldStart], End: oldOffsets[op.oldEnd]},
				NewByteRange:  ByteRange{Start: newOffsets[op.newStart], End: newOffsets[op.newEnd]},
			})
		case opReplace:
			collectChunkHashes(oldEntries[op.oldStart:op.oldEnd], reqSet)
			if collectNewChunks {
				collectChunkHashes(newEntries[op.newStart:op.newEnd], reqSet)
			}
			changedSegments++
			segments = append(segments, PlanSegment{
				Kind:          PlanSegmentChanged,
				OldEntryRange: Range{Start: op.oldStart, End: op.oldEnd},
				NewEntryRange: Range{Start: op.newStart, End: op.newEnd},
				OldByteRange:  ByteRange{Start: oldOffsets[op.oldStart], End: oldOffsets[op.oldEnd]},
				NewByteRange:  ByteRange{Start: newOffsets[op.newStart], End: newOffsets[op.newEnd]},
			})
		}
	}

	requiredHashes := make([]string, 0, len(reqSet))
	for h := range reqSet {
		requiredHashes = append(requiredHashes, h)
	}
	sort.Strings(requiredHashes)

	return &DiffPlan{
		Segments:       segments,
		RequiredHashes: requiredHashes,
		Stats: DiffPlanStats{
			IsIdentical:          changedSegments == 0,
			UnchangedEntries:     unchangedEntries,
			SkippedChunks:        skippedChunks,
			RequiredUniqueChunks: len(requiredHashes),
			ChangedSegments:      changedSegments,
		},
	}, nil
}

// ExecuteDiff (Stage 2, pure compute) computes line diffs over only the changed spans in plan
// using default DiffOptions.
func ExecuteDiff(oldM, newM *Manifest, plan *DiffPlan, chunks map[string][]byte) (*DiffResult, error) {
	return ExecuteDiffWithOptions(oldM, newM, plan, chunks, DiffOptions{})
}

// ExecuteDiffWithOptions (Stage 2, pure compute) computes fine-grained line and optional inline
// diffs over only the changed spans in plan, verifying every referenced chunk hash.
func ExecuteDiffWithOptions(
	oldM, newM *Manifest,
	plan *DiffPlan,
	chunks map[string][]byte,
	options DiffOptions,
) (*DiffResult, error) {
	if err := oldM.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := newM.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := oldM.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	if err := newM.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	if oldM.HashAlg != newM.HashAlg {
		return nil, fmt.Errorf("%w: %s vs %s", ErrHashAlgorithmMismatch, oldM.HashAlg, newM.HashAlg)
	}

	var hunks []DiffHunk
	addedLines := 0
	deletedLines := 0
	baseOldKnown := true
	baseNewKnown := true
	baseOldNL := 0
	baseNewNL := 0

	for _, seg := range plan.Segments {
		if err := validateEntryRange("old", seg.OldEntryRange, len(oldM.Entries)); err != nil {
			return nil, err
		}
		if err := validateEntryRange("new", seg.NewEntryRange, len(newM.Entries)); err != nil {
			return nil, err
		}

		switch seg.Kind {
		case PlanSegmentUnchanged:
			if baseOldKnown || baseNewKnown {
				n, known, err := countUnchangedPairNewlines(oldM, seg.OldEntryRange, newM, seg.NewEntryRange, chunks)
				if err != nil {
					return nil, err
				}
				if known {
					if baseOldKnown {
						baseOldNL += n
					}
					if baseNewKnown {
						baseNewNL += n
					}
				} else {
					baseOldKnown = false
					baseNewKnown = false
				}
			}
		case PlanSegmentChanged:
			oldText, err := assembleSlice(oldM, seg.OldEntryRange, chunks)
			if err != nil {
				return nil, err
			}
			newText, err := assembleSlice(newM, seg.NewEntryRange, chunks)
			if err != nil {
				return nil, err
			}

			var oldBasePtr, newBasePtr *int
			if baseOldKnown {
				v := baseOldNL
				oldBasePtr = &v
			}
			if baseNewKnown {
				v := baseNewNL
				newBasePtr = &v
			}
			segHunks, segAdded, segDeleted := diffChangedSegment(
				oldText, newText,
				seg.OldEntryRange, seg.NewEntryRange,
				seg.OldByteRange, seg.NewByteRange,
				oldBasePtr, newBasePtr,
				options,
			)
			hunks = append(hunks, segHunks...)
			addedLines += segAdded
			deletedLines += segDeleted

			if baseOldKnown {
				baseOldNL += strings.Count(oldText, "\n")
			}
			if baseNewKnown {
				baseNewNL += strings.Count(newText, "\n")
			}
		default:
			return nil, fmt.Errorf("%w: unknown segment kind %q", ErrInvalidDiffPlan, seg.Kind)
		}
	}

	newVer := newM.Version
	return &DiffResult{
		ScopeID:    newM.ScopeID,
		DocID:      newM.DocID,
		OldVersion: oldM.Version,
		NewVersion: &newVer,
		Hunks:      hunks,
		Stats: DiffStats{
			IsIdentical:   len(hunks) == 0,
			SkippedChunks: plan.Stats.SkippedChunks,
			LoadedChunks:  len(plan.RequiredHashes),
			Hunks:         len(hunks),
			AddedLines:    addedLines,
			DeletedLines:  deletedLines,
		},
	}, nil
}

// ExecuteDiffAgainstText (Stage 2, pure compute) computes fine-grained diffs between a stored
// Manifest and unpersisted draftText using a plan from PlanDiffAgainstText.
func ExecuteDiffAgainstText(
	oldM *Manifest,
	draftText string,
	plan *DiffPlan,
	chunks map[string][]byte,
	options DiffOptions,
) (*DiffResult, error) {
	if err := oldM.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := oldM.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}

	var hunks []DiffHunk
	addedLines := 0
	deletedLines := 0
	baseOldNL := 0
	baseNewNL := 0

	for _, seg := range plan.Segments {
		if err := validateEntryRange("old", seg.OldEntryRange, len(oldM.Entries)); err != nil {
			return nil, err
		}
		switch seg.Kind {
		case PlanSegmentUnchanged:
			unchanged, err := sliceDraftText(draftText, seg.NewByteRange)
			if err != nil {
				return nil, err
			}
			nl := strings.Count(unchanged, "\n")
			baseOldNL += nl
			baseNewNL += nl
		case PlanSegmentChanged:
			oldText, err := assembleSlice(oldM, seg.OldEntryRange, chunks)
			if err != nil {
				return nil, err
			}
			newText, err := sliceDraftText(draftText, seg.NewByteRange)
			if err != nil {
				return nil, err
			}
			oldBase := baseOldNL
			newBase := baseNewNL
			segHunks, segAdded, segDeleted := diffChangedSegment(
				oldText, newText,
				seg.OldEntryRange, seg.NewEntryRange,
				seg.OldByteRange, seg.NewByteRange,
				&oldBase, &newBase,
				options,
			)
			hunks = append(hunks, segHunks...)
			addedLines += segAdded
			deletedLines += segDeleted

			baseOldNL += strings.Count(oldText, "\n")
			baseNewNL += strings.Count(newText, "\n")
		default:
			return nil, fmt.Errorf("%w: unknown segment kind %q", ErrInvalidDiffPlan, seg.Kind)
		}
	}

	label := "draft"
	return &DiffResult{
		ScopeID:    oldM.ScopeID,
		DocID:      oldM.DocID,
		OldVersion: oldM.Version,
		NewVersion: nil,
		NewLabel:   &label,
		Hunks:      hunks,
		Stats: DiffStats{
			IsIdentical:   len(hunks) == 0,
			SkippedChunks: plan.Stats.SkippedChunks,
			LoadedChunks:  len(plan.RequiredHashes),
			Hunks:         len(hunks),
			AddedLines:    addedLines,
			DeletedLines:  deletedLines,
		},
	}, nil
}

// FormatUnifiedDiff renders a DiffResult as human-readable unified diff text matching textcas-core.
func FormatUnifiedDiff(result *DiffResult) string {
	var b strings.Builder
	fmt.Fprintf(&b, "--- %s/%s@v%d\n", result.ScopeID, result.DocID, result.OldVersion)
	if result.NewVersion != nil {
		fmt.Fprintf(&b, "+++ %s/%s@v%d\n", result.ScopeID, result.DocID, *result.NewVersion)
	} else {
		label := "draft"
		if result.NewLabel != nil && *result.NewLabel != "" {
			label = *result.NewLabel
		}
		fmt.Fprintf(&b, "+++ %s/%s@%s\n", result.ScopeID, result.DocID, label)
	}

	if result.Stats.IsIdentical {
		fmt.Fprintf(&b, "(no differences; skipped %d unchanged chunk(s), loaded 0 chunks)\n", result.Stats.SkippedChunks)
		return b.String()
	}

	for _, hunk := range result.Hunks {
		if hunk.OldStartLine != nil && hunk.NewStartLine != nil {
			fmt.Fprintf(&b, "@@ -%d,%d +%d,%d @@\n", *hunk.OldStartLine, hunk.OldLineCount, *hunk.NewStartLine, hunk.NewLineCount)
		} else {
			fmt.Fprintf(
				&b,
				"@@ bytes -%d..%d +%d..%d (entries -%d..%d +%d..%d) @@\n",
				hunk.OldByteRange.Start, hunk.OldByteRange.End,
				hunk.NewByteRange.Start, hunk.NewByteRange.End,
				hunk.OldEntryRange.Start, hunk.OldEntryRange.End,
				hunk.NewEntryRange.Start, hunk.NewEntryRange.End,
			)
		}
		for _, line := range hunk.Lines {
			var prefix byte
			switch line.Kind {
			case DiffLineEqual:
				prefix = ' '
			case DiffLineDelete:
				prefix = '-'
			case DiffLineInsert:
				prefix = '+'
			}
			b.WriteByte(prefix)
			if len(line.InlineSpans) == 0 {
				b.WriteString(line.Text)
				if !strings.HasSuffix(line.Text, "\n") {
					b.WriteString("\n\\ No newline at end of file\n")
				}
			} else {
				renderInlineMarkedLine(line.Text, line.InlineSpans, &b)
			}
		}
	}

	fmt.Fprintf(
		&b,
		"# stats: +%d -%d lines | hunks=%d | skipped_chunks=%d | loaded_chunks=%d\n",
		result.Stats.AddedLines,
		result.Stats.DeletedLines,
		result.Stats.Hunks,
		result.Stats.SkippedChunks,
		result.Stats.LoadedChunks,
	)
	return b.String()
}

func diffChangedSegment(
	oldText, newText string,
	oldEntryRange, newEntryRange Range,
	oldByteRange, newByteRange ByteRange,
	baseOldNL, baseNewNL *int,
	options DiffOptions,
) ([]DiffHunk, int, int) {
	oldLines := splitLinesKeepEnding(oldText)
	newLines := splitLinesKeepEnding(newText)
	oldLineOffsets := computeLineByteOffsets(oldByteRange.Start, oldLines)
	newLineOffsets := computeLineByteOffsets(newByteRange.Start, newLines)

	ops := diffSlicesMyers(oldLines, newLines)
	var groups [][]diffOp
	if options.ContextLines != nil {
		groups = groupOps(ops, *options.ContextLines)
	} else if len(ops) > 0 {
		groups = [][]diffOp{ops}
	}

	var hunks []DiffHunk
	addedTotal := 0
	deletedTotal := 0

	for _, group := range groups {
		if len(group) == 0 {
			continue
		}
		first := group[0]
		last := group[len(group)-1]
		oldStartIdx := first.oldStart
		oldEndIdx := last.oldEnd
		newStartIdx := first.newStart
		newEndIdx := last.newEnd

		var lines []DiffLine
		groupAdded := 0
		groupDeleted := 0
		for _, op := range group {
			switch op.kind {
			case opEqual:
				for i := op.oldStart; i < op.oldEnd; i++ {
					lines = append(lines, DiffLine{Kind: DiffLineEqual, Text: oldLines[i]})
				}
			case opDelete:
				for i := op.oldStart; i < op.oldEnd; i++ {
					groupDeleted++
					lines = append(lines, DiffLine{Kind: DiffLineDelete, Text: oldLines[i]})
				}
			case opInsert:
				for j := op.newStart; j < op.newEnd; j++ {
					groupAdded++
					lines = append(lines, DiffLine{Kind: DiffLineInsert, Text: newLines[j]})
				}
			case opReplace:
				for i := op.oldStart; i < op.oldEnd; i++ {
					groupDeleted++
					lines = append(lines, DiffLine{Kind: DiffLineDelete, Text: oldLines[i]})
				}
				for j := op.newStart; j < op.newEnd; j++ {
					groupAdded++
					lines = append(lines, DiffLine{Kind: DiffLineInsert, Text: newLines[j]})
				}
			}
		}
		if groupAdded == 0 && groupDeleted == 0 {
			continue
		}
		if options.InlineDiff {
			annotateInlineSpans(lines)
		}
		addedTotal += groupAdded
		deletedTotal += groupDeleted

		oldCount := oldEndIdx - oldStartIdx
		newCount := newEndIdx - newStartIdx
		var oldStartLine, newStartLine *int
		if baseOldNL != nil {
			v := *baseOldNL + oldStartIdx
			if oldCount > 0 {
				v++
			}
			oldStartLine = &v
		}
		if baseNewNL != nil {
			v := *baseNewNL + newStartIdx
			if newCount > 0 {
				v++
			}
			newStartLine = &v
		}

		hunks = append(hunks, DiffHunk{
			OldEntryRange: oldEntryRange,
			NewEntryRange: newEntryRange,
			OldByteRange:  ByteRange{Start: oldLineOffsets[oldStartIdx], End: oldLineOffsets[oldEndIdx]},
			NewByteRange:  ByteRange{Start: newLineOffsets[newStartIdx], End: newLineOffsets[newEndIdx]},
			OldStartLine:  oldStartLine,
			OldLineCount:  oldCount,
			NewStartLine:  newStartLine,
			NewLineCount:  newCount,
			Lines:         lines,
		})
	}
	return hunks, addedTotal, deletedTotal
}

func annotateInlineSpans(lines []DiffLine) {
	i := 0
	for i < len(lines) {
		if lines[i].Kind != DiffLineDelete {
			i++
			continue
		}
		delStart := i
		for i < len(lines) && lines[i].Kind == DiffLineDelete {
			i++
		}
		delEnd := i
		insStart := i
		for i < len(lines) && lines[i].Kind == DiffLineInsert {
			i++
		}
		insEnd := i

		pairCount := delEnd - delStart
		if insEnd-insStart < pairCount {
			pairCount = insEnd - insStart
		}
		for k := 0; k < pairCount; k++ {
			oldSpans, newSpans := computeInlineSpans(lines[delStart+k].Text, lines[insStart+k].Text)
			lines[delStart+k].InlineSpans = oldSpans
			lines[insStart+k].InlineSpans = newSpans
		}
	}
}

type inlineToken struct {
	text  string
	start int
	end   int
}

func computeInlineSpans(oldLine, newLine string) ([]InlineSpan, []InlineSpan) {
	oldBody, oldNL := splitLineEnding(oldLine)
	newBody, newNL := splitLineEnding(newLine)

	oldTokens := tokenizeInline(oldBody)
	newTokens := tokenizeInline(newBody)
	oldSlices := make([]string, len(oldTokens))
	for i, t := range oldTokens {
		oldSlices[i] = t.text
	}
	newSlices := make([]string, len(newTokens))
	for i, t := range newTokens {
		newSlices[i] = t.text
	}

	ops := diffSlicesMyers(oldSlices, newSlices)
	var oldSpans, newSpans []InlineSpan

	for _, op := range ops {
		switch op.kind {
		case opEqual:
			if op.oldEnd > op.oldStart {
				oldSpans = pushMergedSpan(oldSpans, InlineSpanEqual, Range{
					Start: oldTokens[op.oldStart].start,
					End:   oldTokens[op.oldEnd-1].end,
				})
				newSpans = pushMergedSpan(newSpans, InlineSpanEqual, Range{
					Start: newTokens[op.newStart].start,
					End:   newTokens[op.newEnd-1].end,
				})
			}
		case opDelete:
			if op.oldEnd > op.oldStart {
				oldSpans = pushMergedSpan(oldSpans, InlineSpanDelete, Range{
					Start: oldTokens[op.oldStart].start,
					End:   oldTokens[op.oldEnd-1].end,
				})
			}
		case opInsert:
			if op.newEnd > op.newStart {
				newSpans = pushMergedSpan(newSpans, InlineSpanInsert, Range{
					Start: newTokens[op.newStart].start,
					End:   newTokens[op.newEnd-1].end,
				})
			}
		case opReplace:
			if op.oldEnd > op.oldStart {
				oldSpans = pushMergedSpan(oldSpans, InlineSpanDelete, Range{
					Start: oldTokens[op.oldStart].start,
					End:   oldTokens[op.oldEnd-1].end,
				})
			}
			if op.newEnd > op.newStart {
				newSpans = pushMergedSpan(newSpans, InlineSpanInsert, Range{
					Start: newTokens[op.newStart].start,
					End:   newTokens[op.newEnd-1].end,
				})
			}
		}
	}

	if oldNL == newNL {
		if oldNL != "" {
			oldSpans = pushMergedSpan(oldSpans, InlineSpanEqual, Range{Start: len(oldBody), End: len(oldLine)})
			newSpans = pushMergedSpan(newSpans, InlineSpanEqual, Range{Start: len(newBody), End: len(newLine)})
		}
	} else {
		if oldNL != "" {
			oldSpans = pushMergedSpan(oldSpans, InlineSpanDelete, Range{Start: len(oldBody), End: len(oldLine)})
		}
		if newNL != "" {
			newSpans = pushMergedSpan(newSpans, InlineSpanInsert, Range{Start: len(newBody), End: len(newLine)})
		}
	}
	return oldSpans, newSpans
}

func pushMergedSpan(spans []InlineSpan, kind InlineSpanKind, r Range) []InlineSpan {
	if r.Start >= r.End {
		return spans
	}
	if n := len(spans); n > 0 && spans[n-1].Kind == kind && spans[n-1].ByteRange.End == r.Start {
		spans[n-1].ByteRange.End = r.End
		return spans
	}
	return append(spans, InlineSpan{Kind: kind, ByteRange: r})
}

func tokenizeInline(s string) []inlineToken {
	var tokens []inlineToken
	for i := 0; i < len(s); {
		r, size := utf8.DecodeRuneInString(s[i:])
		if isWordRune(r) {
			start := i
			i += size
			for i < len(s) {
				nr, ns := utf8.DecodeRuneInString(s[i:])
				if isWordRune(nr) {
					i += ns
				} else {
					break
				}
			}
			tokens = append(tokens, inlineToken{text: s[start:i], start: start, end: i})
		} else if r == ' ' || r == '\t' {
			start := i
			i += size
			for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
				i++
			}
			tokens = append(tokens, inlineToken{text: s[start:i], start: start, end: i})
		} else {
			tokens = append(tokens, inlineToken{text: s[i : i+size], start: i, end: i + size})
			i += size
		}
	}
	return tokens
}

func isWordRune(r rune) bool {
	return (unicode.IsLetter(r) || unicode.IsDigit(r) || r == '_') && !isCJKRune(r)
}

func isCJKRune(r rune) bool {
	return (r >= 0x3400 && r <= 0x4DBF) ||
		(r >= 0x4E00 && r <= 0x9FFF) ||
		(r >= 0xF900 && r <= 0xFAFF) ||
		(r >= 0x3040 && r <= 0x30FF) ||
		(r >= 0x31F0 && r <= 0x31FF) ||
		(r >= 0x1100 && r <= 0x11FF) ||
		(r >= 0xAC00 && r <= 0xD7AF) ||
		(r >= 0x20000 && r <= 0x323AF)
}

func splitLineEnding(line string) (string, string) {
	if strings.HasSuffix(line, "\r\n") {
		return line[:len(line)-2], "\r\n"
	}
	if strings.HasSuffix(line, "\n") {
		return line[:len(line)-1], "\n"
	}
	return line, ""
}

func renderInlineMarkedLine(line string, spans []InlineSpan, b *strings.Builder) {
	body, nl := splitLineEnding(line)
	bodyLen := len(body)
	for _, span := range spans {
		start := span.ByteRange.Start
		end := span.ByteRange.End
		if start > bodyLen {
			start = bodyLen
		}
		if end > bodyLen {
			end = bodyLen
		}
		if start >= end {
			continue
		}
		slice := body[start:end]
		switch span.Kind {
		case InlineSpanEqual:
			b.WriteString(slice)
		case InlineSpanDelete:
			b.WriteString("[-")
			b.WriteString(slice)
			b.WriteString("-]")
		case InlineSpanInsert:
			b.WriteString("{+")
			b.WriteString(slice)
			b.WriteString("+}")
		}
	}
	if nl == "" {
		b.WriteString("\n\\ No newline at end of file\n")
	} else {
		b.WriteString(nl)
	}
}

func splitLinesKeepEnding(text string) []string {
	if text == "" {
		return nil
	}
	var lines []string
	start := 0
	for i := 0; i < len(text); i++ {
		if text[i] == '\n' {
			lines = append(lines, text[start:i+1])
			start = i + 1
		}
	}
	if start < len(text) {
		lines = append(lines, text[start:])
	}
	return lines
}

func computeLineByteOffsets(base uint64, lines []string) []uint64 {
	offsets := make([]uint64, len(lines)+1)
	acc := base
	offsets[0] = acc
	for i, l := range lines {
		acc += uint64(len(l))
		offsets[i+1] = acc
	}
	return offsets
}

func computeEntryByteOffsets(entries []ManifestEntry) []uint64 {
	offsets := make([]uint64, len(entries)+1)
	var acc uint64
	for i, e := range entries {
		acc += e.ByteLen()
		offsets[i+1] = acc
	}
	return offsets
}

func entrySignatures(alg HashAlg, entries []ManifestEntry) ([]string, error) {
	sigs := make([]string, len(entries))
	for i, e := range entries {
		switch e.Type {
		case EntryTypeInline:
			h, err := HashString(alg, e.Text)
			if err != nil {
				return nil, err
			}
			sigs[i] = h
		case EntryTypeChunk:
			sigs[i] = e.Hash
		case EntryTypeTree:
			return nil, fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		default:
			return nil, fmt.Errorf("%w: %q", ErrUnsupportedEntryType, e.Type)
		}
	}
	return sigs, nil
}

func countChunkEntries(entries []ManifestEntry) int {
	n := 0
	for _, e := range entries {
		if e.Type == EntryTypeChunk {
			n++
		}
	}
	return n
}

func collectChunkHashes(entries []ManifestEntry, out map[string]struct{}) {
	for _, e := range entries {
		if e.Type == EntryTypeChunk {
			out[e.Hash] = struct{}{}
		}
	}
}

func validateEntryRange(side string, r Range, length int) error {
	if r.Start < 0 || r.Start > r.End || r.End > length {
		return fmt.Errorf("%w: %s entry range %d..%d out of bounds (len=%d)", ErrInvalidDiffPlan, side, r.Start, r.End, length)
	}
	return nil
}

func sliceDraftText(draft string, r ByteRange) (string, error) {
	if r.Start > r.End || r.End > uint64(len(draft)) {
		return "", fmt.Errorf("%w: draft byte range %d..%d invalid for draft length %d", ErrInvalidDiffPlan, r.Start, r.End, len(draft))
	}
	start := int(r.Start)
	end := int(r.End)
	if !utf8.ValidString(draft[start:end]) {
		return "", fmt.Errorf("%w: draft byte range %d..%d splits UTF-8 codepoint", ErrInvalidDiffPlan, start, end)
	}
	return draft[start:end], nil
}

func assembleSlice(m *Manifest, r Range, chunks map[string][]byte) (string, error) {
	var b strings.Builder
	for _, entry := range m.Entries[r.Start:r.End] {
		switch entry.Type {
		case EntryTypeInline:
			b.WriteString(entry.Text)
		case EntryTypeChunk:
			raw, ok := chunks[entry.Hash]
			if !ok {
				return "", fmt.Errorf("%w: %s", ErrMissingChunk, entry.Hash)
			}
			verified, err := VerifyChunk(m.HashAlg, entry.Hash, entry.Size, raw)
			if err != nil {
				return "", err
			}
			b.WriteString(verified)
		case EntryTypeTree:
			return "", fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		default:
			return "", fmt.Errorf("%w: %q", ErrUnsupportedEntryType, entry.Type)
		}
	}
	return b.String(), nil
}

func countUnchangedPairNewlines(
	oldM *Manifest, oldRange Range,
	newM *Manifest, newRange Range,
	chunks map[string][]byte,
) (int, bool, error) {
	if oldRange.End-oldRange.Start == newRange.End-newRange.Start {
		total := 0
		for i := 0; i < oldRange.End-oldRange.Start; i++ {
			oe := oldM.Entries[oldRange.Start+i]
			ne := newM.Entries[newRange.Start+i]
			if oe.Type == EntryTypeInline {
				total += strings.Count(oe.Text, "\n")
				continue
			}
			if ne.Type == EntryTypeInline {
				total += strings.Count(ne.Text, "\n")
				continue
			}
			if oe.Type == EntryTypeChunk {
				raw, ok := chunks[oe.Hash]
				if !ok {
					return 0, false, nil
				}
				verified, err := VerifyChunk(oldM.HashAlg, oe.Hash, oe.Size, raw)
				if err != nil {
					return 0, false, err
				}
				total += strings.Count(verified, "\n")
				continue
			}
			return 0, false, fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		}
		return total, true, nil
	}
	n, ok, err := tryCountEntriesNewlines(oldM, oldRange, chunks)
	if err != nil || ok {
		return n, ok, err
	}
	return tryCountEntriesNewlines(newM, newRange, chunks)
}

func tryCountEntriesNewlines(m *Manifest, r Range, chunks map[string][]byte) (int, bool, error) {
	total := 0
	for _, e := range m.Entries[r.Start:r.End] {
		switch e.Type {
		case EntryTypeInline:
			total += strings.Count(e.Text, "\n")
		case EntryTypeChunk:
			raw, ok := chunks[e.Hash]
			if !ok {
				return 0, false, nil
			}
			verified, err := VerifyChunk(m.HashAlg, e.Hash, e.Size, raw)
			if err != nil {
				return 0, false, err
			}
			total += strings.Count(verified, "\n")
		case EntryTypeTree:
			return 0, false, fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		}
	}
	return total, true, nil
}
